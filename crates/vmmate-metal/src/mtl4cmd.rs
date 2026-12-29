//! Metal 4 command submission (macOS 26 and later; docs/designs/d3d12-mtl4.md §5):
//! `MTL4CommandQueue`, `MTL4CommandAllocator`, `MTL4CommandBuffer`, `MTL4ArgumentTable`,
//! `MTL4CounterHeap` (timestamps) and commit feedback. The pass descriptor and the render and
//! compute encoders are in mtl4enc.rs; the Metal 4 compiler stays in mtl4.rs.
//!
//! Metal 4 objects retain nothing: a command buffer does not keep its pipelines, buffers,
//! textures or residency sets alive, and resources are untracked (no automatic hazards). The
//! caller keeps every object an encoded buffer names alive until the buffer's completion
//! (a `signal_event` value it waited for), and orders writes with the encoders' barriers.
//!
//! Every resource a command buffer touches must be resident through a residency set attached
//! to the queue ([`Mtl4Queue::add_residency_set`]) or to the buffer
//! ([`Mtl4CommandBuffer::use_residency_set`], after [`Mtl4CommandBuffer::begin`]: begin drops
//! earlier calls, MTL4CommandBuffer.h).
//!
//! Thread safety follows Apple's headers: the queue is `Send + Sync` (`NS_SWIFT_SENDABLE`);
//! allocators, command buffers, argument tables and counter heaps are `Send` only (one owner
//! at a time). An allocator serves one recording command buffer at a time.
//!
//! Availability is checked at run time ([`Device::mtl4_commands_unavailable`]) and every
//! constructor fails with a reason rather than crashing on an older system or GPU.

use crate::mtl4enc::{Mtl4ComputeEncoder, Mtl4RenderEncoder};
use crate::residency::ResidencySet;
use crate::sampler::responds;
use crate::{
    Buffer, Device, Drawable, Id, Pool, Sel, SharedEvent, class, description, os_major_version,
    release,
};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// MTLGPUFamilyMetal4.
const FAMILY_METAL4: isize = 5002;

/// MTLStages (MTLCommandEncoder.h, macOS 26): the stages a Metal 4 barrier orders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stages(pub usize);

impl Stages {
    pub const NONE: Stages = Stages(0);
    pub const VERTEX: Stages = Stages(1 << 0);
    pub const FRAGMENT: Stages = Stages(1 << 1);
    pub const TILE: Stages = Stages(1 << 2);
    pub const OBJECT: Stages = Stages(1 << 3);
    pub const MESH: Stages = Stages(1 << 4);
    pub const RESOURCE_STATE: Stages = Stages(1 << 26);
    pub const DISPATCH: Stages = Stages(1 << 27);
    pub const BLIT: Stages = Stages(1 << 28);
    pub const ACCELERATION_STRUCTURE: Stages = Stages(1 << 29);
    pub const MACHINE_LEARNING: Stages = Stages(1 << 30);
    /// MTLStageAll = NSIntegerMax.
    pub const ALL: Stages = Stages(isize::MAX as usize);

    pub fn contains(self, o: Stages) -> bool {
        self.0 & o.0 == o.0
    }
}

impl std::ops::BitOr for Stages {
    type Output = Stages;
    fn bitor(self, o: Stages) -> Stages {
        Stages(self.0 | o.0)
    }
}

impl std::ops::BitOrAssign for Stages {
    fn bitor_assign(&mut self, o: Stages) {
        self.0 |= o.0;
    }
}

/// MTLRenderStages (MTLRenderCommandEncoder.h): the stages an argument table binds to and a
/// render encoder timestamp follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RenderStages(pub usize);

impl RenderStages {
    pub const VERTEX: RenderStages = RenderStages(1 << 0);
    pub const FRAGMENT: RenderStages = RenderStages(1 << 1);
    pub const TILE: RenderStages = RenderStages(1 << 2);
    pub const OBJECT: RenderStages = RenderStages(1 << 3);
    pub const MESH: RenderStages = RenderStages(1 << 4);
}

impl std::ops::BitOr for RenderStages {
    type Output = RenderStages;
    fn bitor(self, o: RenderStages) -> RenderStages {
        RenderStages(self.0 | o.0)
    }
}

/// MTL4VisibilityOptions (MTL4CommandEncoder.h): what a barrier also makes visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Visibility(pub usize);

impl Visibility {
    pub const NONE: Visibility = Visibility(0);
    /// Flush caches so the writes are visible device-wide (other queues, the CPU).
    pub const DEVICE: Visibility = Visibility(1 << 0);
    /// Make writes through one alias of a heap allocation visible through another.
    pub const RESOURCE_ALIAS: Visibility = Visibility(1 << 1);
}

impl std::ops::BitOr for Visibility {
    type Output = Visibility;
    fn bitor(self, o: Visibility) -> Visibility {
        Visibility(self.0 | o.0)
    }
}

/// MTL4TimestampGranularity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampGranularity {
    /// The GPU may place the timestamp anywhere near the command (cheapest).
    Relaxed = 0,
    /// The timestamp splits the encoder's work exactly here (may cost performance).
    Precise = 1,
}

/// NSRange, passed by value (two NSUIntegers).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct NsRange {
    pub(crate) location: usize,
    pub(crate) length: usize,
}

/// MTL4BufferRange, passed by value (a GPU address and a length).
#[repr(C)]
#[derive(Clone, Copy)]
struct BufferRange {
    address: u64,
    length: u64,
}

impl Device {
    /// Why Metal 4 command submission cannot be used on this system and GPU, or None when it
    /// can: macOS 26, the MTL4 classes, the device's factory selectors and MTLGPUFamilyMetal4
    /// are all checked.
    pub fn mtl4_commands_unavailable(&self) -> Option<String> {
        let os = os_major_version();
        if os < 26 {
            return Some(format!("macOS {os}: Metal 4 command buffers need macOS 26"));
        }
        for name in [
            "MTL4CommandQueueDescriptor",
            "MTL4CommitOptions",
            "MTL4RenderPassDescriptor",
            "MTL4ArgumentTableDescriptor",
        ] {
            if class(name).is_null() {
                return Some(format!("class {name} missing"));
            }
        }
        for s in [
            sel!("newMTL4CommandQueueWithDescriptor:error:"),
            sel!("newCommandAllocator"),
            sel!("newCommandBuffer"),
            sel!("newArgumentTableWithDescriptor:error:"),
        ] {
            if !responds(self.raw(), s) {
                return Some("the device lacks a Metal 4 factory method".into());
            }
        }
        if !self.supports_family(FAMILY_METAL4) {
            return Some(format!(
                "GPU family Apple{} without MTLGPUFamilyMetal4",
                self.gpu_caps().apple_family
            ));
        }
        None
    }

    /// A Metal 4 command queue (`newMTL4CommandQueueWithDescriptor:error:`) labelled `label`.
    pub fn new_mtl4_queue(&self, label: &str) -> Result<Mtl4Queue, String> {
        if let Some(why) = self.mtl4_commands_unavailable() {
            return Err(why);
        }
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        // SAFETY: the class exists (checked above); `new` returns a +1 descriptor released
        // below; setLabel: copies the autoreleased NSString; the factory returns a +1 queue
        // or nil with an autoreleased NSError (drained by `_pool`).
        let q = unsafe {
            let d = new(class!("MTL4CommandQueueDescriptor"), sel!("new"));
            set_obj(
                d,
                sel!("setLabel:"),
                crate::ns_string(&label.replace('\0', " ")),
            );
            let q = make(
                self.raw(),
                sel!("newMTL4CommandQueueWithDescriptor:error:"),
                d,
                &mut err,
            );
            release(d);
            q
        };
        if q.is_null() {
            return Err(format!("newMTL4CommandQueue failed: {}", description(err)));
        }
        Ok(Mtl4Queue(q))
    }

    /// A command allocator (`newCommandAllocator`): the memory command buffers encode into.
    pub fn new_mtl4_allocator(&self) -> Result<Mtl4Allocator, String> {
        if let Some(why) = self.mtl4_commands_unavailable() {
            return Err(why);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        // SAFETY: the device responds (checked above); returns a +1 allocator or nil.
        let a = unsafe { f(self.raw(), sel!("newCommandAllocator")) };
        if a.is_null() {
            return Err("newCommandAllocator failed".into());
        }
        Ok(Mtl4Allocator {
            raw: a,
            busy: Arc::new(AtomicBool::new(false)),
        })
    }

    /// A reusable command buffer (`newCommandBuffer`), idle until [`Mtl4CommandBuffer::begin`].
    pub fn new_mtl4_command_buffer(&self) -> Result<Mtl4CommandBuffer, String> {
        if let Some(why) = self.mtl4_commands_unavailable() {
            return Err(why);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: the device responds (checked above); returns a +1 command buffer or nil.
        let cb = unsafe { f(self.raw(), sel!("newCommandBuffer")) };
        if cb.is_null() {
            return Err("newCommandBuffer failed".into());
        }
        Ok(Mtl4CommandBuffer {
            raw: cb,
            state: Cell::new(CbState::Idle),
            allocator: std::ptr::null_mut(),
            allocator_busy: None,
            render: None,
            compute: None,
            tile_limits: self.tile_limits(),
        })
    }

    /// An argument table with `d`'s capacities (`newArgumentTableWithDescriptor:error:`).
    pub fn new_argument_table(&self, d: &ArgumentTableDesc) -> Result<ArgumentTable, String> {
        if let Some(why) = self.mtl4_commands_unavailable() {
            return Err(why);
        }
        d.check()?;
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        // SAFETY: the class exists (checked above); `new` returns a +1 descriptor released
        // below; NSUInteger and BOOL property setters; the factory returns a +1 table or nil
        // with an autoreleased NSError.
        let t = unsafe {
            let desc = new(class!("MTL4ArgumentTableDescriptor"), sel!("new"));
            set(desc, sel!("setMaxBufferBindCount:"), d.max_buffers as usize);
            set(
                desc,
                sel!("setMaxTextureBindCount:"),
                d.max_textures as usize,
            );
            set(
                desc,
                sel!("setMaxSamplerStateBindCount:"),
                d.max_samplers as usize,
            );
            set_bool(desc, sel!("setInitializeBindings:"), d.initialize_bindings);
            set_bool(
                desc,
                sel!("setSupportAttributeStrides:"),
                d.attribute_strides,
            );
            let t = make(
                self.raw(),
                sel!("newArgumentTableWithDescriptor:error:"),
                desc,
                &mut err,
            );
            release(desc);
            t
        };
        if t.is_null() {
            return Err(format!("newArgumentTable failed: {}", description(err)));
        }
        Ok(ArgumentTable { raw: t, desc: *d })
    }

    /// A timestamp counter heap of `count` entries (`newCounterHeapWithDescriptor:error:`).
    pub fn new_timestamp_heap(&self, count: u32) -> Result<CounterHeap, String> {
        if count == 0 {
            return Err("empty counter heap".into());
        }
        if !responds(self.raw(), sel!("newCounterHeapWithDescriptor:error:"))
            || class("MTL4CounterHeapDescriptor").is_null()
        {
            return Err("no MTL4CounterHeap (macOS 26+)".into());
        }
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, Sel, isize));
        let set_count = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        // SAFETY: the class and selector exist (checked above); `new` returns a +1 descriptor
        // released below; MTL4CounterHeapTypeTimestamp = 1; the factory returns +1 or nil with
        // an autoreleased NSError.
        let h = unsafe {
            let d = new(class!("MTL4CounterHeapDescriptor"), sel!("new"));
            set(d, sel!("setType:"), 1);
            set_count(d, sel!("setCount:"), count as usize);
            let h = make(
                self.raw(),
                sel!("newCounterHeapWithDescriptor:error:"),
                d,
                &mut err,
            );
            release(d);
            h
        };
        if h.is_null() {
            return Err(format!("newCounterHeap failed: {}", description(err)));
        }
        Ok(CounterHeap {
            raw: h,
            count,
            entry: self.timestamp_entry_size() as u64,
        })
    }

    /// A new fence (`newFence`).
    pub fn new_fence(&self) -> Result<Fence, String> {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: every MTLDevice has newFence (macOS 10.13+); it returns +1 or nil.
        let raw = unsafe { f(self.raw(), sel!("newFence")) };
        if raw.is_null() {
            return Err("newFence returned nil".into());
        }
        Ok(Fence { raw })
    }

    /// A (CPU, GPU) timestamp pair taken together (`sampleTimestamps:gpuTimestamp:`): the
    /// executor's clock answers (GetClockCalibration) take the GPU value from it.
    pub fn sample_timestamps(&self) -> (u64, u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, *mut u64, *mut u64));
        let (mut cpu, mut gpu) = (0u64, 0u64);
        // SAFETY: every MTLDevice has sampleTimestamps:gpuTimestamp: (macOS 10.15+); it writes
        // two MTLTimestamps.
        unsafe {
            f(
                self.raw(),
                sel!("sampleTimestamps:gpuTimestamp:"),
                &mut cpu,
                &mut gpu,
            )
        };
        (cpu, gpu)
    }

    /// GPU timestamp ticks per second (`queryTimestampFrequency`), 0 where unknown.
    pub fn timestamp_frequency(&self) -> u64 {
        if !responds(self.raw(), sel!("queryTimestampFrequency")) {
            return 0;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: the device responds (checked above); returns a uint64_t.
        unsafe { f(self.raw(), sel!("queryTimestampFrequency")) }
    }

    /// Bytes per resolved timestamp entry in a GPU-timeline resolve
    /// (`sizeOfCounterHeapEntry:`), 0 where unknown.
    pub fn timestamp_entry_size(&self) -> usize {
        if !responds(self.raw(), sel!("sizeOfCounterHeapEntry:")) {
            return 0;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, isize) -> usize);
        // SAFETY: the device responds (checked above); MTL4CounterHeapTypeTimestamp = 1.
        unsafe { f(self.raw(), sel!("sizeOfCounterHeapEntry:"), 1) }
    }
}

/// A Metal 4 command queue.
pub struct Mtl4Queue(Id);
owned!(Mtl4Queue);

/// What Metal reports once a commit's command buffers finished (`MTL4CommitFeedback`).
#[derive(Clone, Debug, PartialEq)]
pub struct CommitFeedback {
    /// The NSError's code (MTL4CommandQueueError: 1 timeout, 2 not permitted, 3 out of
    /// memory, 5 access revoked, 6 internal) and description, None on success.
    pub error: Option<(isize, String)>,
    /// GPU start and end of the commit's work, in seconds of the host clock
    /// (CFTimeInterval, as `-[MTLCommandBuffer GPUStartTime]`).
    pub gpu_start: f64,
    pub gpu_end: f64,
}

/// Called once per commit with its feedback, on a Metal dispatch queue thread. It must not
/// panic (it runs under an `extern "C"` block invoke, where a panic aborts) and should return
/// quickly (Metal serialises feedback on its queue).
pub type CommitHandler = Box<dyn Fn(CommitFeedback) + Send + Sync>;

impl Mtl4Queue {
    fn ids(cbs: &[&Mtl4CommandBuffer]) -> Result<Vec<Id>, String> {
        if cbs.is_empty() {
            return Err("empty commit".into());
        }
        let ids = cbs
            .iter()
            .map(|cb| match cb.state.get() {
                CbState::Ended => Ok(cb.raw),
                s => Err(format!("committing a command buffer that is {s:?}")),
            })
            .collect::<Result<Vec<Id>, String>>()?;
        if ids.iter().enumerate().any(|(i, a)| ids[..i].contains(a)) {
            return Err("the same command buffer twice in one commit".into());
        }
        Ok(ids)
    }

    /// Commits `cbs` in order (`commit:count:`). Each must be ended and not yet committed
    /// since it was last begun: Metal never sees a recording buffer, and a buffer is not
    /// committed twice (whether Metal allows it is undocumented, plan §13 H3).
    pub fn commit(&self, cbs: &[&Mtl4CommandBuffer]) -> Result<(), String> {
        let ids = Self::ids(cbs)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Id, usize));
        // SAFETY: a live queue and `ids.len()` ended, live command buffers.
        unsafe { f(self.0, sel!("commit:count:"), ids.as_ptr(), ids.len()) };
        for cb in cbs {
            cb.state.set(CbState::Committed);
        }
        Ok(())
    }

    /// [`Mtl4Queue::commit`] with a feedback handler (`commit:count:options:`, an
    /// `MTL4CommitOptions` with `addFeedbackHandler:`): `handler` runs once when the commit's
    /// work finished or failed, with its error and GPU times.
    pub fn commit_with_feedback(
        &self,
        cbs: &[&Mtl4CommandBuffer],
        handler: CommitHandler,
    ) -> Result<(), String> {
        let ids = Self::ids(cbs)?;
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let add = msg!(unsafe extern "C" fn(Id, Sel, *const FeedbackBlock));
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Id, usize, Id));
        let handler = Arc::new(handler);
        let block = FeedbackBlock::new(&handler);
        // SAFETY: `new` returns +1 options released below; addFeedbackHandler: copies the
        // stack block (Block_copy, which takes its own handler reference through
        // feedback_copy) before it returns; a live queue and ended, live command buffers.
        unsafe {
            let o = new(class!("MTL4CommitOptions"), sel!("new"));
            if o.is_null() {
                return Err("MTL4CommitOptions unavailable".into());
            }
            add(o, sel!("addFeedbackHandler:"), &block);
            f(
                self.0,
                sel!("commit:count:options:"),
                ids.as_ptr(),
                ids.len(),
                o,
            );
            release(o);
        }
        for cb in cbs {
            cb.state.set(CbState::Committed);
        }
        Ok(())
    }

    /// Validates that `cbs` can be passed to [`Mtl4Queue::commit_with_feedback`] before any
    /// queue-level operation (`waitForDrawable:`) is issued.
    pub fn can_commit_with_feedback(&self, cbs: &[&Mtl4CommandBuffer]) -> Result<(), String> {
        let _ = Self::ids(cbs)?;
        if class("MTL4CommitOptions").is_null() {
            return Err("MTL4CommitOptions unavailable".into());
        }
        Ok(())
    }

    /// Schedules a wait on this queue until the display is done with `drawable`
    /// (`waitForDrawable:`), before committing command buffers that render into it.
    pub fn wait_for_drawable(&self, drawable: &Drawable) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandQueue waitForDrawable:] with a live drawable.
        unsafe { f(self.0, sel!("waitForDrawable:"), drawable.raw()) }
    }

    /// Schedules a signal on this queue once earlier commits finished rendering into
    /// `drawable` (`signalDrawable:`), before [`Drawable::present`].
    pub fn signal_drawable(&self, drawable: &Drawable) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandQueue signalDrawable:] with a live drawable.
        unsafe { f(self.0, sel!("signalDrawable:"), drawable.raw()) }
    }

    /// The GPU sets `event` to `value` once every earlier commit of this queue completed.
    pub fn signal_event(&self, event: &SharedEvent, value: u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, u64));
        // SAFETY: -[MTL4CommandQueue signalEvent:value:] with a live event.
        unsafe { f(self.0, sel!("signalEvent:value:"), event.raw(), value) }
    }

    /// Every commit of this queue keeps `set`'s committed allocations resident (at most 32
    /// sets per queue, MTL4CommandQueue.h).
    pub fn add_residency_set(&self, set: &ResidencySet) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandQueue addResidencySet:] with a live set (the queue retains it).
        unsafe { f(self.0, sel!("addResidencySet:"), set.raw()) }
    }

    pub fn remove_residency_set(&self, set: &ResidencySet) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandQueue removeResidencySet:] with a live set.
        unsafe { f(self.0, sel!("removeResidencySet:"), set.raw()) }
    }
}

/// The block Metal calls with an `MTL4CommitFeedback` (a stack block with copy and dispose
/// helpers holding one `Arc` reference per copy, as layer.rs's presented handler).
#[repr(C)]
struct FeedbackBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut FeedbackBlock, Id),
    descriptor: *const FeedbackDescriptor,
    handler: *const CommitHandler,
}

#[repr(C)]
struct FeedbackDescriptor {
    reserved: usize,
    size: usize,
    copy: unsafe extern "C" fn(*mut FeedbackBlock, *const FeedbackBlock),
    dispose: unsafe extern "C" fn(*const FeedbackBlock),
}

/// BLOCK_HAS_COPY_DISPOSE.
const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;

unsafe extern "C" {
    static _NSConcreteStackBlock: [*const c_void; 32];
}

static FEEDBACK_DESCRIPTOR: FeedbackDescriptor = FeedbackDescriptor {
    reserved: 0,
    size: std::mem::size_of::<FeedbackBlock>(),
    copy: feedback_copy,
    dispose: feedback_dispose,
};

/// The feedback's fields (`fb` nil: no error, zero times).
///
/// # Safety
/// `fb` is nil or a live `MTL4CommitFeedback`.
unsafe fn read_feedback(fb: Id) -> CommitFeedback {
    if fb.is_null() {
        return CommitFeedback {
            error: None,
            gpu_start: 0.0,
            gpu_end: 0.0,
        };
    }
    let _pool = Pool::new();
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let time = msg!(unsafe extern "C" fn(Id, Sel) -> f64);
    let code = msg!(unsafe extern "C" fn(Id, Sel) -> isize);
    // SAFETY: property getters of a live feedback object (the caller's contract): an
    // autoreleased NSError or nil, CFTimeInterval doubles; -[NSError code] on a live error.
    unsafe {
        let e = get(fb, sel!("error"));
        CommitFeedback {
            error: (!e.is_null()).then(|| (code(e, sel!("code")), description(e))),
            gpu_start: time(fb, sel!("GPUStartTime")),
            gpu_end: time(fb, sel!("GPUEndTime")),
        }
    }
}

unsafe extern "C" fn feedback_invoke(block: *mut FeedbackBlock, fb: Id) {
    // SAFETY: `block` is a live copy holding a reference to its handler; `fb` is the feedback
    // Metal passes (live for the call).
    unsafe { (*(*block).handler)(read_feedback(fb)) }
}

unsafe extern "C" fn feedback_copy(_dst: *mut FeedbackBlock, src: *const FeedbackBlock) {
    // SAFETY: the runtime copied the block's bytes into `dst`; the copy holds one more reference.
    unsafe { Arc::increment_strong_count((*src).handler) };
}

unsafe extern "C" fn feedback_dispose(block: *const FeedbackBlock) {
    // SAFETY: drops the reference `feedback_copy` took for this copy.
    unsafe { Arc::decrement_strong_count((*block).handler) };
}

impl FeedbackBlock {
    /// A stack block that borrows `handler` (a copy of it takes a reference of its own).
    fn new(handler: &Arc<CommitHandler>) -> FeedbackBlock {
        FeedbackBlock {
            isa: std::ptr::addr_of!(_NSConcreteStackBlock).cast(),
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: feedback_invoke,
            descriptor: &FEEDBACK_DESCRIPTOR,
            handler: Arc::as_ptr(handler),
        }
    }
}

/// The memory command buffers encode into. It serves one recording command buffer at a time
/// and may be reused once that buffer ended; [`Mtl4Allocator::reset`] frees its memory once
/// every buffer encoded from it completed.
pub struct Mtl4Allocator {
    raw: Id,
    /// Set while a command buffer records from it (shared with that buffer).
    busy: Arc<AtomicBool>,
}

// SAFETY: one owner at a time may use the allocator from any thread (Metal documents no
// thread affinity; it is not documented as safe for concurrent use, so not Sync).
unsafe impl Send for Mtl4Allocator {}

impl Drop for Mtl4Allocator {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl Mtl4Allocator {
    pub fn raw(&self) -> Id {
        self.raw
    }

    /// Bytes of the allocator's internal heaps (`allocatedSize`).
    pub fn allocated_size(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: -[MTL4CommandAllocator allocatedSize] on a live allocator.
        unsafe { f(self.raw, sel!("allocatedSize")) }
    }

    /// Marks the allocator's memory for reuse (`reset`). The caller guarantees every command
    /// buffer encoded from it completed on the GPU (its signalled serial); this is the one GPU
    /// lifetime contract of the allocator. Refused while a buffer records from it.
    pub fn reset(&self) -> Result<(), String> {
        if self.busy.load(Ordering::Acquire) {
            return Err("reset of an allocator a command buffer records from".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: -[MTL4CommandAllocator reset] on a live allocator no buffer records from
        // (GPU completion is the caller's contract).
        unsafe { f(self.raw, sel!("reset")) };
        Ok(())
    }
}

/// Where a [`Mtl4CommandBuffer`] is in its cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CbState {
    /// Created, never begun.
    Idle,
    /// Between `begin` and `end`: encoders may be opened.
    Recording,
    /// Ended, ready to commit.
    Ended,
    /// Committed since it was last begun.
    Committed,
}

/// A reusable Metal 4 command buffer: begin on an allocator, encode, end, commit; begin again
/// once the GPU completed it. Keep it alive until then (the caller's serial): Metal 4 documents
/// no retain of committed buffers. It owns the encoder it records into (at most one at a time):
/// opening another, ending the buffer or dropping it ends the open one.
pub struct Mtl4CommandBuffer {
    pub(crate) raw: Id,
    state: Cell<CbState>,
    /// The allocator while recording (+1, released at `end`).
    allocator: Id,
    /// That allocator's busy flag while recording (cleared at `end`).
    allocator_busy: Option<Arc<AtomicBool>>,
    pub(crate) render: Option<Mtl4RenderEncoder>,
    pub(crate) compute: Option<Mtl4ComputeEncoder>,
    pub(crate) tile_limits: crate::TileLimits,
}

// SAFETY: a command buffer (with its encoder) may move to another thread between uses; it is
// not Sync (encoding takes `&mut self`; the commit state is a Cell).
unsafe impl Send for Mtl4CommandBuffer {}

impl Mtl4CommandBuffer {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn state(&self) -> CbState {
        self.state.get()
    }

    pub(crate) fn check_recording(&self) -> Result<(), String> {
        match self.state.get() {
            CbState::Recording => Ok(()),
            s => Err(format!("encoding into a command buffer that is {s:?}")),
        }
    }

    /// Starts recording on `alloc` (`beginCommandBufferWithAllocator:`). Earlier
    /// [`Mtl4CommandBuffer::use_residency_set`] calls no longer apply. A buffer committed
    /// before may be begun again only once the GPU completed it (the caller's serial).
    pub fn begin(&mut self, alloc: &Mtl4Allocator) -> Result<(), String> {
        if self.state.get() == CbState::Recording {
            return Err("begin on a recording command buffer".into());
        }
        if alloc.busy.swap(true, Ordering::AcqRel) {
            return Err("begin on an allocator another command buffer records from".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live command buffer that is not recording and a live allocator no other
        // buffer records from, retained until `end` (Metal 4 buffers retain nothing).
        unsafe {
            f(
                self.raw,
                sel!("beginCommandBufferWithAllocator:"),
                alloc.raw,
            )
        };
        self.allocator = crate::retain(alloc.raw);
        self.allocator_busy = Some(alloc.busy.clone());
        self.state.set(CbState::Recording);
        Ok(())
    }

    /// Ends the open encoder and the recording (`endCommandBuffer`); the allocator is free
    /// for another command buffer.
    pub fn end(&mut self) -> Result<(), String> {
        self.check_recording()?;
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: a recording command buffer with no open encoder.
        unsafe { f(self.raw, sel!("endCommandBuffer")) };
        release(std::mem::replace(&mut self.allocator, std::ptr::null_mut()));
        if let Some(b) = self.allocator_busy.take() {
            b.store(false, Ordering::Release);
        }
        self.state.set(CbState::Ended);
        Ok(())
    }

    /// Ends the open render or compute encoder, if any.
    pub fn end_encoding(&mut self) {
        self.render = None;
        self.compute = None;
    }

    pub fn set_label(&self, label: &str) {
        crate::set_label(self.raw, label);
    }

    /// This recording's work keeps `set`'s committed allocations resident.
    pub fn use_residency_set(&mut self, set: &ResidencySet) -> Result<(), String> {
        self.check_recording()?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTL4CommandBuffer useResidencySet:] on a recording buffer with a live set.
        unsafe { f(self.raw, sel!("useResidencySet:"), set.raw()) };
        Ok(())
    }

    /// [`Mtl4CommandBuffer::use_residency_set`] for several sets in one call.
    pub fn use_residency_sets(&mut self, sets: &[&ResidencySet]) -> Result<(), String> {
        self.check_recording()?;
        if sets.is_empty() {
            return Ok(());
        }
        let ids: Vec<Id> = sets.iter().map(|s| s.raw()).collect();
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Id, usize));
        // SAFETY: a recording buffer and `ids.len()` live sets.
        unsafe {
            f(
                self.raw,
                sel!("useResidencySets:count:"),
                ids.as_ptr(),
                ids.len(),
            )
        };
        Ok(())
    }

    /// The open render encoder, if any.
    pub fn render_encoder(&mut self) -> Option<&mut Mtl4RenderEncoder> {
        self.render.as_mut()
    }

    /// The open compute encoder, if any.
    pub fn compute_encoder(&mut self) -> Option<&mut Mtl4ComputeEncoder> {
        self.compute.as_mut()
    }

    /// A GPU timestamp into entry `index` of `heap` once the buffer's earlier work completed
    /// (`writeTimestampIntoHeap:atIndex:`). Ends the open encoder.
    pub fn write_timestamp(&mut self, heap: &CounterHeap, index: u32) -> Result<(), String> {
        self.check_recording()?;
        heap.check(index, 1)?;
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: a recording buffer with no open encoder, a live timestamp heap and an index
        // inside it (checked above).
        unsafe {
            f(
                self.raw,
                sel!("writeTimestampIntoHeap:atIndex:"),
                heap.raw,
                index as usize,
            )
        };
        Ok(())
    }

    /// Resolves entries [first, first + n) of `heap` into `dst` at byte `offset`
    /// ([`Device::timestamp_entry_size`] bytes each, 8-byte aligned) on the GPU timeline, in
    /// the Blit stage (`resolveCounterHeap:withRange:intoBuffer:waitFence:updateFence:`), after
    /// `wait` is updated if given (Metal does not order the resolve after the timestamp writes
    /// on its own). Ends the open encoder.
    pub fn resolve_counter_heap(
        &mut self,
        heap: &CounterHeap,
        first: u32,
        n: u32,
        dst: &Buffer,
        offset: u64,
        wait: Option<&Fence>,
    ) -> Result<(), String> {
        self.check_recording()?;
        heap.check(first, n)?;
        let len = u64::from(n) * heap.entry;
        if heap.entry == 0
            || !offset.is_multiple_of(8)
            || offset.checked_add(len).is_none_or(|e| e > dst.len() as u64)
        {
            return Err(format!(
                "resolve of {n} entries of {} bytes at {offset} into a {}-byte buffer",
                heap.entry,
                dst.len()
            ));
        }
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, NsRange, BufferRange, Id, Id));
        // SAFETY: a recording buffer with no open encoder, a live heap, a range inside it
        // (checked above), a destination range the caller owns, a live fence or nil.
        unsafe {
            f(
                self.raw,
                sel!("resolveCounterHeap:withRange:intoBuffer:waitFence:updateFence:"),
                heap.raw,
                NsRange {
                    location: first as usize,
                    length: n as usize,
                },
                BufferRange {
                    address: dst.gpu_address() + offset,
                    length: len,
                },
                wait.map_or(std::ptr::null_mut(), Fence::raw),
                std::ptr::null_mut(),
            )
        };
        Ok(())
    }
}

impl Drop for Mtl4CommandBuffer {
    fn drop(&mut self) {
        if self.state.get() == CbState::Recording {
            let _ = self.end();
        }
        release(self.raw);
    }
}

/// Most buffers an argument table binds (MTL4ArgumentTable.h: 31).
pub const MAX_TABLE_BUFFERS: u32 = 31;
/// Most textures an argument table binds (128).
pub const MAX_TABLE_TEXTURES: u32 = 128;
/// Most sampler states an argument table binds (16).
pub const MAX_TABLE_SAMPLERS: u32 = 16;

/// An argument table's capacities (`MTL4ArgumentTableDescriptor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArgumentTableDesc {
    /// 1..=31.
    pub max_buffers: u32,
    pub max_textures: u32,
    pub max_samplers: u32,
    /// Metal zero-initialises the bindings at creation (the validation layer then reports
    /// reads of unset slots).
    pub initialize_bindings: bool,
    /// Buffers may carry a per-binding vertex stride ([`ArgumentTable::set_address_stride`],
    /// for pipelines whose vertex layouts use [`crate::DYNAMIC_STRIDE`]).
    pub attribute_strides: bool,
}

impl ArgumentTableDesc {
    fn check(&self) -> Result<(), String> {
        if !(1..=MAX_TABLE_BUFFERS).contains(&self.max_buffers)
            || self.max_textures > MAX_TABLE_TEXTURES
            || self.max_samplers > MAX_TABLE_SAMPLERS
        {
            return Err(format!("argument table capacities {self:?}"));
        }
        Ok(())
    }
}

/// An `MTL4ArgumentTable`: the buffer addresses, textures and samplers a stage reads, bound to
/// encoders with `set_argument_table`. Binding is by GPU address and resource id; the table
/// retains nothing.
///
/// `set_texture`, `set_sampler` and `set_resource` are single-thread only in practice: on G14
/// (M2) they take a device-wide driver lock (4 threads 5.5x slower,
/// docs/designs/metal4-encoding.md), so parallel encoders bind addresses only.
pub struct ArgumentTable {
    raw: Id,
    desc: ArgumentTableDesc,
}

// SAFETY: one owner at a time may use the table from any thread; not documented as safe for
// concurrent use, so not Sync.
unsafe impl Send for ArgumentTable {}

impl Drop for ArgumentTable {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl ArgumentTable {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn desc(&self) -> ArgumentTableDesc {
        self.desc
    }

    fn slot(index: u32, max: u32, what: &str) -> Result<usize, String> {
        if index >= max {
            return Err(format!("{what} slot {index} outside the table's {max}"));
        }
        Ok(index as usize)
    }

    /// Buffer slot `index` reads from GPU address `address` (`setAddress:atIndex:`).
    pub fn set_address(&mut self, index: u32, address: u64) -> Result<(), String> {
        let i = Self::slot(index, self.desc.max_buffers, "buffer")?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, usize));
        // SAFETY: a live table and a slot inside it (checked above).
        unsafe { f(self.raw, sel!("setAddress:atIndex:"), address, i) };
        Ok(())
    }

    /// Buffer slot `index` reads vertices `stride` bytes apart from `address`
    /// (`setAddress:attributeStride:atIndex:`; the table needs `attribute_strides`).
    pub fn set_address_stride(
        &mut self,
        index: u32,
        address: u64,
        stride: u32,
    ) -> Result<(), String> {
        if !self.desc.attribute_strides {
            return Err("argument table without attribute strides".into());
        }
        let i = Self::slot(index, self.desc.max_buffers, "buffer")?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, usize, usize));
        // SAFETY: a live table with attribute strides and a slot inside it (checked above).
        unsafe {
            f(
                self.raw,
                sel!("setAddress:attributeStride:atIndex:"),
                address,
                stride as usize,
                i,
            )
        };
        Ok(())
    }

    /// Buffer slot `index` holds resource id `id` (an acceleration structure or intersection
    /// function table; `setResource:atBufferIndex:`). Single-thread only (see the type).
    pub fn set_resource(&mut self, index: u32, id: u64) -> Result<(), String> {
        let i = Self::slot(index, self.desc.max_buffers, "buffer")?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, usize));
        // SAFETY: a live table and a slot inside it; MTLResourceID is one u64 passed in a
        // register.
        unsafe { f(self.raw, sel!("setResource:atBufferIndex:"), id, i) };
        Ok(())
    }

    /// Texture slot `index` holds the texture with resource id `id`
    /// ([`crate::Texture::gpu_resource_id`]; `setTexture:atIndex:`). Single-thread only.
    pub fn set_texture(&mut self, index: u32, id: u64) -> Result<(), String> {
        let i = Self::slot(index, self.desc.max_textures, "texture")?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, usize));
        // SAFETY: a live table and a slot inside it; MTLResourceID by value (one u64).
        unsafe { f(self.raw, sel!("setTexture:atIndex:"), id, i) };
        Ok(())
    }

    /// Sampler slot `index` holds the sampler with resource id `id`
    /// ([`crate::Sampler::gpu_resource_id`]; `setSamplerState:atIndex:`). Single-thread only.
    pub fn set_sampler(&mut self, index: u32, id: u64) -> Result<(), String> {
        let i = Self::slot(index, self.desc.max_samplers, "sampler")?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, usize));
        // SAFETY: a live table and a slot inside it; MTLResourceID by value (one u64).
        unsafe { f(self.raw, sel!("setSamplerState:atIndex:"), id, i) };
        Ok(())
    }
}

/// A timestamp counter heap (`MTL4CounterHeap` of type Timestamp).
pub struct CounterHeap {
    raw: Id,
    count: u32,
    /// Bytes per resolved entry (`sizeOfCounterHeapEntry:`).
    entry: u64,
}

// SAFETY: one owner at a time may use the heap from any thread; not documented as safe for
// concurrent use, so not Sync.
unsafe impl Send for CounterHeap {}

impl Drop for CounterHeap {
    fn drop(&mut self) {
        release(self.raw);
    }
}

/// An `MTLFence` (`newFence`): orders GPU work on one queue, e.g. a counter heap resolve after
/// the encoder that wrote the timestamps.
pub struct Fence {
    raw: Id,
}

// SAFETY: fences are thread-safe Metal objects; the GPU, not this handle, carries their state.
unsafe impl Send for Fence {}
// SAFETY: as above; no Rust-side state.
unsafe impl Sync for Fence {}

impl Drop for Fence {
    fn drop(&mut self) {
        release(self.raw);
    }
}

impl Fence {
    pub fn raw(&self) -> Id {
        self.raw
    }
}

impl CounterHeap {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub(crate) fn check(&self, first: u32, n: u32) -> Result<(), String> {
        match first.checked_add(n) {
            Some(end) if n > 0 && end <= self.count => Ok(()),
            _ => Err(format!(
                "counter range {first}+{n} outside a heap of {}",
                self.count
            )),
        }
    }

    /// Entries [first, first + n) as GPU ticks ([`Device::timestamp_frequency`] per second),
    /// resolved on the CPU (`resolveCounterRange:`); the caller waited for the writes.
    pub fn resolve(&self, first: u32, n: u32) -> Result<Vec<u64>, String> {
        self.check(first, n)?;
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel, NsRange) -> Id);
        let len = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        let bytes = msg!(unsafe extern "C" fn(Id, Sel) -> *const u8);
        // SAFETY: a live heap and a range inside it (checked above); the NSData is autoreleased
        // into `_pool` and copied out before it drains.
        unsafe {
            let d = f(
                self.raw,
                sel!("resolveCounterRange:"),
                NsRange {
                    location: first as usize,
                    length: n as usize,
                },
            );
            if d.is_null() {
                return Err("resolveCounterRange returned nil".into());
            }
            let l = len(d, sel!("length"));
            let p = bytes(d, sel!("bytes"));
            if p.is_null() || l < n as usize * 8 {
                return Err(format!(
                    "resolveCounterRange gave {l} bytes for {n} entries"
                ));
            }
            let s = std::slice::from_raw_parts(p, l);
            Ok(s.as_chunks::<8>()
                .0
                .iter()
                .take(n as usize)
                .map(|c| u64::from_le_bytes(*c))
                .collect())
        }
    }

    /// Marks entries [first, first + n) invalid (`invalidateCounterRange:`).
    pub fn invalidate(&self, first: u32, n: u32) -> Result<(), String> {
        self.check(first, n)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, NsRange));
        // SAFETY: a live heap and a range inside it (checked above).
        unsafe {
            f(
                self.raw,
                sel!("invalidateCounterRange:"),
                NsRange {
                    location: first as usize,
                    length: n as usize,
                },
            )
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The enum and option values against the SDK headers this Mac builds with (skipped where
    /// no SDK is installed): a wrong bit would order the wrong stages.
    #[test]
    fn stage_and_option_values_match_the_sdk_headers() {
        let Ok(out) = std::process::Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
        else {
            eprintln!("no xcrun: skipped");
            return;
        };
        let sdk = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let dir =
            std::path::Path::new(&sdk).join("System/Library/Frameworks/Metal.framework/Headers");
        let Ok(enc) = std::fs::read_to_string(dir.join("MTLCommandEncoder.h")) else {
            eprintln!("no Metal headers at {}: skipped", dir.display());
            return;
        };
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).expect(f);
        // the right-hand side of `name ... = value` (API_AVAILABLE annotations may sit between)
        let value = |text: &str, name: &str| -> String {
            let line = text
                .lines()
                .find(|l| {
                    let t = l.trim_start();
                    t.strip_prefix(name)
                        .is_some_and(|r| r.starts_with([' ', '=']) && r.contains('='))
                })
                .unwrap_or_else(|| panic!("{name} not in the header"));
            line.rsplit('=')
                .next()
                .expect("value")
                .trim()
                .trim_end_matches(',')
                .trim()
                .to_string()
        };
        let num = |v: &str| -> usize {
            let v = v
                .trim_start_matches('(')
                .trim_end_matches(')')
                .replace("1UL", "1");
            if let Some(b) = v.strip_prefix("1 << ") {
                1 << b.trim().parse::<u32>().expect("shift")
            } else if v == "NSIntegerMax" {
                isize::MAX as usize
            } else {
                v.parse().unwrap_or_else(|_| panic!("number {v:?}"))
            }
        };
        for (name, s) in [
            ("MTLStageVertex", Stages::VERTEX),
            ("MTLStageFragment", Stages::FRAGMENT),
            ("MTLStageTile", Stages::TILE),
            ("MTLStageObject", Stages::OBJECT),
            ("MTLStageMesh", Stages::MESH),
            ("MTLStageResourceState", Stages::RESOURCE_STATE),
            ("MTLStageDispatch", Stages::DISPATCH),
            ("MTLStageBlit", Stages::BLIT),
            (
                "MTLStageAccelerationStructure",
                Stages::ACCELERATION_STRUCTURE,
            ),
            ("MTLStageMachineLearning", Stages::MACHINE_LEARNING),
            ("MTLStageAll", Stages::ALL),
        ] {
            assert_eq!(num(&value(&enc, name)), s.0, "{name}");
        }
        let enc4 = read("MTL4CommandEncoder.h");
        for (name, v) in [
            ("MTL4VisibilityOptionNone", Visibility::NONE),
            ("MTL4VisibilityOptionDevice", Visibility::DEVICE),
            (
                "MTL4VisibilityOptionResourceAlias",
                Visibility::RESOURCE_ALIAS,
            ),
        ] {
            assert_eq!(num(&value(&enc4, name)), v.0, "{name}");
        }
        let render = read("MTLRenderCommandEncoder.h");
        for (name, v) in [
            ("MTLRenderStageVertex", RenderStages::VERTEX),
            ("MTLRenderStageFragment", RenderStages::FRAGMENT),
            ("MTLRenderStageTile", RenderStages::TILE),
            ("MTLRenderStageObject", RenderStages::OBJECT),
            ("MTLRenderStageMesh", RenderStages::MESH),
        ] {
            assert_eq!(num(&value(&render, name)), v.0, "{name}");
        }
        let r4 = read("MTL4RenderCommandEncoder.h");
        assert_eq!(
            num(&value(&r4, "MTL4RenderEncoderOptionSuspending")),
            crate::RenderEncoderOptions::SUSPENDING.0
        );
        assert_eq!(
            num(&value(&r4, "MTL4RenderEncoderOptionResuming")),
            crate::RenderEncoderOptions::RESUMING.0
        );
        let ts = read("MTL4Counters.h");
        assert_eq!(
            num(&value(&ts, "MTL4TimestampGranularityPrecise")),
            TimestampGranularity::Precise as usize
        );
        let pass = read("MTLRenderPass.h");
        for (name, v) in [
            ("MTLStoreActionDontCare", crate::StoreAction::DontCare),
            ("MTLStoreActionStore", crate::StoreAction::Store),
            (
                "MTLStoreActionMultisampleResolve",
                crate::StoreAction::MultisampleResolve,
            ),
            (
                "MTLStoreActionStoreAndMultisampleResolve",
                crate::StoreAction::StoreAndMultisampleResolve,
            ),
            ("MTLStoreActionUnknown", crate::StoreAction::Unknown),
        ] {
            assert_eq!(num(&value(&pass, name)), v as usize, "{name}");
        }
        assert_eq!(num(&value(&pass, "MTLVisibilityResultTypeAccumulate")), 1);
    }

    #[test]
    fn stage_masks_combine() {
        let s = Stages::VERTEX | Stages::FRAGMENT;
        assert!(s.contains(Stages::VERTEX) && !s.contains(Stages::DISPATCH));
        assert!(Stages::ALL.contains(Stages::MACHINE_LEARNING | Stages::BLIT));
        let mut m = Stages::NONE;
        m |= Stages::DISPATCH;
        assert_eq!(m, Stages::DISPATCH);
        assert_eq!((RenderStages::VERTEX | RenderStages::FRAGMENT).0, 3);
        assert_eq!((Visibility::DEVICE | Visibility::RESOURCE_ALIAS).0, 3);
    }

    #[test]
    fn argument_table_capacities_are_checked_before_metal() {
        let ok = ArgumentTableDesc {
            max_buffers: 31,
            max_textures: 128,
            max_samplers: 16,
            initialize_bindings: false,
            attribute_strides: true,
        };
        assert!(ok.check().is_ok());
        for bad in [
            ArgumentTableDesc {
                max_buffers: 0,
                ..ok
            },
            ArgumentTableDesc {
                max_buffers: 32,
                ..ok
            },
            ArgumentTableDesc {
                max_textures: 129,
                ..ok
            },
            ArgumentTableDesc {
                max_samplers: 17,
                ..ok
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert_eq!(ArgumentTable::slot(30, 31, "buffer"), Ok(30));
        assert!(ArgumentTable::slot(31, 31, "buffer").is_err());
    }

    /// The feedback block as the runtime sees it: Block_copy takes a handler reference,
    /// invoking the copy with a nil feedback reports no error and zero times, Block_release
    /// drops the reference.
    #[test]
    fn a_copied_feedback_block_calls_its_handler_and_releases_it() {
        use std::sync::atomic::{AtomicU64, Ordering};
        unsafe extern "C" {
            fn _Block_copy(b: *const c_void) -> *mut c_void;
            fn _Block_release(b: *const c_void);
        }
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        let handler: Arc<CommitHandler> = Arc::new(Box::new(move |fb| {
            assert_eq!(
                fb,
                CommitFeedback {
                    error: None,
                    gpu_start: 0.0,
                    gpu_end: 0.0
                }
            );
            c.fetch_add(1, Ordering::Relaxed);
        }));
        let block = FeedbackBlock::new(&handler);
        // SAFETY: a valid stack block with copy/dispose helpers; the copy is released below.
        let heap = unsafe { _Block_copy(std::ptr::addr_of!(block).cast()) };
        assert!(!heap.is_null());
        assert_eq!(Arc::strong_count(&handler), 2);
        // SAFETY: `heap` is a FeedbackBlock copy; a nil feedback is handled by read_feedback.
        unsafe {
            let b = heap.cast::<FeedbackBlock>();
            ((*b).invoke)(b, std::ptr::null_mut());
            _Block_release(heap);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(Arc::strong_count(&handler), 1);
    }
}
