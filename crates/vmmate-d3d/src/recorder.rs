//! D3D11 -> vmmate-gpucmd recording: the platform-independent half of VMMate's
//! Direct3D 11. The COM layer translates D3D11 structs into wire structs and calls the
//! [`Recorder`]; the recorder owns the command ring's producer end and the upload heap,
//! allocates object ids, tracks pipeline/binding state lazily and forms render passes.
//!
//! Stream contract (what the consumer can rely on):
//! - Object ids: one `u32` namespace, allocated monotonically from 1, never reused. `0`
//!   in a state/binding field means "none / D3D11 default state".
//! - Passes: every `Draw*` is inside `BeginPass`..`EndPass`. By default a pass is
//!   self-contained: the consumer starts it with nothing bound, and the producer (re)sends
//!   `SetState`, `SetDynamic`, viewports, scissors and every non-empty binding before the
//!   first draw that needs them; within a pass only changes are sent. Under protocol 1.40
//!   (`MINOR_PERSIST_PASS`, `VMMATE_D3D_PERSIST_PASS=1`), the producer emits
//!   `Ext::PersistPass { persist: true }` outside a pass: graphics bindings then persist
//!   across `BeginPass` (and any `Ext::PersistPass` resets them and switches mode).
//! - Clears: a clear of a currently bound target that happens before the pass's first
//!   draw becomes that attachment's `LoadAction::Clear` in `BeginPass`. A clear of a bound
//!   target in an open pass ends the pass (the next draw begins a new one, clearing).
//!   Clears that cannot be folded (unbound view, or no draw follows) are emitted as
//!   `ClearRenderTargetView` / `ClearDepthStencilView` — outside passes in legacy mode, or
//!   directly inside the open pass for provably unbound targets under `Ext::PersistPass`
//!   (likewise for `Ext::Discard` of a provably unbound resource/view; the consumer holds
//!   mid-pass clears and splits the encoder only if a later command observes that texture).
//! - `Create*`, `Destroy` and `UpdateSubresource` may appear inside a pass; they are
//!   ordered with respect to the draws around them (the consumer renames buffers or
//!   splits its encoder as it sees fit). `Present` and `Fence` are always outside passes.
//!   So are the protocol 1.1 transfers (`CopyResource`, `CopySubresourceRegion`,
//!   `ResolveSubresource`, `GenerateMips`, `Readback`): before one, pending clears go out
//!   as out-of-pass clears and the pass ends. `CreateTexture1D/3D` behave like `Create*`.
//! - Compute (protocol 1.3): `Dispatch`, `DispatchIndirect`, `ClearUnorderedAccessView`
//!   and `CopyStructureCount` are outside passes too (pending clears first, then the
//!   pass ends). Compute state (`SetComputeShader` and the `ShaderStage::Compute`
//!   bindings, UAVs included) is not pass state: the consumer keeps it until changed,
//!   and the producer sends only changes, right before a dispatch. Pixel-shader UAVs
//!   (`SetUnorderedAccessViews` with `ShaderStage::Pixel`) are pass state like the other
//!   draw bindings. UAV initial counts go out with the binding when the app passes any.
//! - Readback (Map(READ) of a staging resource): `Readback` into a fresh, zero-filled heap
//!   range, then `Fence`, commit, kick; the producer waits for `completed_fence` and copies
//!   the range out. A consumer that skips `Readback` (1.0 executor, the in-process drain)
//!   therefore yields zeros. Ranges larger than one heap chunk are read in bands (slice
//!   groups, then row bands; byte ranges for buffers), each its own Readback + Fence.
//! - Large data lives in the upload heap (`Data::Heap`, offsets into the heap mapping).
//!   A heap range stays valid until the consumer reports the first `Fence` emitted after
//!   it as completed (ring header `completed_fence`).
//! - Submission: `Producer::commit` happens at Flush, Present and when the ring or heap
//!   is full; each commit that published something calls the [`Kick`] hook, which must
//!   return once the consumer has consumed what was committed.

use std::collections::VecDeque;

// an explicit path: vmmate-gpu's and vmmate-d3d9's tests include this file by #[path]
#[path = "recorder/ts.rs"]
pub mod ts;
// chunk mode (D3D12 parallel replay); an explicit path for the same reason
#[path = "recorder/chunk.rs"]
pub mod chunk;
// zero-copy dynamic constant-buffer slab ring; an explicit path for the same reason
#[path = "recorder/dyncb.rs"]
pub mod dyncb;
// partial-rectangle clear shaders; an explicit path for the same reason
#[path = "rectclear.rs"]
pub mod rectclear;
pub use rectclear::ColorKind;
// KA1: full-ring back-pressure with a consumer thread (an explicit path for the same reason)
#[cfg(test)]
#[path = "recorder/kick_tests.rs"]
mod kick_tests;
// G21: ring waits on the read cursor (an explicit path for the same reason)
#[cfg(test)]
#[path = "recorder/wait_word_tests.rs"]
mod wait_word_tests;

use vmmate_gpucmd::cmd::{
    Box3, ColorAttachment, DepthAttachment, DynamicState, LoadAction, PipelineState, Rect,
    ShaderStage, VertexBuffer, Viewport, limits,
};
use vmmate_gpucmd::ring::{self, Consumer, Producer, PushError, RingError};
use vmmate_gpucmd::{Any, Cmd, Command, Data, Ext, List};

/// Ring data capacity (the mapping is [`ring::ring_bytes`] of it).
pub const RING_CAPACITY: usize = 4 << 20;
/// Ring size with `VMMATE_GPU_KICK_ASYNC=1` (KA1, docs/designs/gpu-kick-async.md): a few frames
/// of a heavy title, so the app records frame N+1 while the executor still encodes frame N
/// (Presents still bound how far it runs ahead, [`Recorder::set_frames_in_flight`]).
/// One device per 64-bit process gets it (vmmate-d3d com.rs `large_ring`); the others keep
/// [`RING_CAPACITY`].
pub const RING_CAPACITY_KICK_ASYNC: usize = 16 << 20;
/// Longest a ring-full wait with back-pressure ([`Recorder::set_kick_async`]) polls for space
/// without the executor taking a record before it falls back to synchronous kicks (an executor
/// that stopped draining).
const BACKPRESSURE_MAX: std::time::Duration = std::time::Duration::from_secs(2);
/// Consecutive fallbacks after which a recorder stops waiting for space.
const BACKPRESSURE_FALLBACKS: u32 = 3;
/// G21 (`VMMATE_D3D_WAIT_WORD`): longest one sleep on the read cursor lasts before a ring wait
/// re-checks the executor's health (a publish, an executor error or a GPU hang wakes it sooner).
const WAIT_WORD_MS: u32 = 2;
/// Polls a ring wait spins before it sleeps on the read cursor or, without it, yields.
const WAIT_SPINS: u32 = 64;
/// Upload heap size.
pub const HEAP_SIZE: usize = 32 << 20;
/// Payloads up to this size go inline in the ring; larger ones through the upload heap.
pub const INLINE_MAX: usize = 4096;
/// Alignment of upload-heap allocations (safe for any Metal buffer offset use).
pub const HEAP_ALIGN: u64 = 256;
/// Largest single upload-heap allocation; bigger uploads are split into several updates.
pub const HEAP_CHUNK: u64 = HEAP_SIZE as u64 / 4;
/// How many times the producer re-kicks while waiting for ring/heap space before it
/// gives up on one command (the device then stops recording).
const WAIT_LIMIT: u32 = 20_000;
/// Commands since the last kick from which an app's Flush submits at once
/// ([`Recorder::flush_hint`]); a game frame is thousands, a UI's canvas a few dozen.
pub const FLUSH_HINT_MIN_COMMANDS: u64 = 256;

/// Called after a commit that published commands (and when the ring/heap is full). Must
/// return once the consumer has consumed everything committed so far.
pub type Kick = Box<dyn FnMut() + Send>;

/// An asynchronous executor ([`Recorder::set_async`]): `kick(present_hwnd)` only wakes the
/// executor thread (it returns at once; `present_hwnd` is the window of a Present in what
/// was committed, 0 if none, so the executor can place it), and `wait(fence, timeout_ms)`
/// blocks until the fence completed or the timeout passed and returns the last completed
/// fence ([`ring::WAIT_REMOVED`]: the consumer removed the device and the fence did not
/// complete; `u64::MAX`: the executor is gone).
pub struct Async {
    pub kick: Box<dyn FnMut(u64) + Send>,
    pub wait: Box<dyn FnMut(u64, u32) -> u64 + Send>,
}

/// F3 (`VMMATE_D3D_UNLOCKED_WAIT=1`, docs/designs/d3d-unlocked-wait.md): the executor's
/// blocking fence wait (`magic_gpu_wait`: the last completed fence once `value` completed or
/// the timeout passed, [`ring::WAIT_REMOVED`] once the consumer removed the device and the
/// fence did not complete, `u64::MAX` once the executor is gone), callable from any thread
/// without the recorder's lock.
pub type SharedWait = std::sync::Arc<dyn Fn(u64, u32) -> u64 + Send + Sync>;

/// A fence wait taken under the recorder's lock and run after it was released (F3): the
/// fence is submitted, so only the GPU stands between the waiter and its completion, and
/// the wait reads nothing but the ring's completed-fence word and the executor's wait hook.
#[must_use = "dropping a ticket loses its wait: the GPU may still use what the caller hands out"]
pub struct FenceTicket {
    value: u64,
    cell: vmmate_gpucmd::FenceCell,
    wait: SharedWait,
    cause: usize,
    /// `VMMATE_RING_SPACE_WAIT=1`'s reserve when the ticket is one of its waits (heap room, a
    /// Present's frame latency): the wait also ends on an executor error or a hung GPU, as the
    /// reserve's ring wait does. None for F3's tickets (unchanged).
    reserve: Option<std::sync::Arc<RingReserve>>,
}

impl FenceTicket {
    /// The fence this ticket waits for.
    pub fn value(&self) -> u64 {
        self.value
    }

    /// Whether the fence completed (one Acquire load).
    pub fn done(&self) -> bool {
        self.cell.get() >= self.value
    }

    /// Blocks until the fence completed (true) or the wait gave up (the bound of a locked
    /// wait: [`FENCE_WAITS`] x [`FENCE_WAIT_MS`], or the executor is gone). Timed into the
    /// ticket's boundary column, as the locked wait would have been.
    ///
    /// # Safety
    /// The recorder that issued the ticket must still be alive (its ring holds the
    /// completed-fence word): hold the `Arc` the recorder lives in while waiting.
    pub unsafe fn wait(&self) -> bool {
        let stop = || {
            self.reserve
                .as_ref()
                .is_some_and(|r| r.cell.consumer_status().is_some() || r.cell.gpu_hung())
        };
        let present = self
            .reserve
            .as_ref()
            .filter(|_| self.cause == crate::bstats::col::FW_PRESENT_NS && !self.done())
            .map(|r| (r, std::time::Instant::now()));
        let ok = wait_loop(
            &|| self.cell.get(),
            &*self.wait,
            &stop,
            self.value,
            self.cause,
        );
        if let Some((r, t0)) = present {
            use std::sync::atomic::Ordering::Relaxed;
            let ns = t0.elapsed().as_nanos() as u64;
            r.present_waits.fetch_add(1, Relaxed);
            r.present_wait_ns.fetch_add(ns, Relaxed);
            r.present_wait_max_ns.fetch_max(ns, Relaxed);
        }
        if !ok {
            crate::stats::COUNTS.fence_timeouts.bump();
            eprintln!(
                "vmmate-d3d: fence {} timed out (GPU not completing fences)",
                self.value
            );
        }
        ok
    }
}

/// The blocking part of a fence wait, without the recorder: `completed` reads the fence
/// word, `wait` blocks in the executor, `stop` (checked before each blocking step) ends it
/// early. Counted (fence waits, the cause's time) only when it blocks, as [`Tx::wait_async`]
/// is.
pub(crate) fn wait_loop(
    completed: &dyn Fn() -> u64,
    wait: &dyn Fn(u64, u32) -> u64,
    stop: &dyn Fn() -> bool,
    value: u64,
    cause: usize,
) -> bool {
    if completed() >= value {
        return true;
    }
    let t = super::prof::start();
    let timer = crate::bstats::Timer::start();
    let mut stall = crate::stall::begin(crate::stall::Kind::Fence, false);
    let detail = |ended: Option<bool>| {
        fence_detail(
            value,
            completed(),
            cause,
            "with the recorder lock released",
            ended,
        )
    };
    let mut ok = false;
    for _ in 0..FENCE_WAITS {
        if completed() >= value {
            ok = true;
            break;
        }
        if stop() {
            ok = completed() >= value;
            break;
        }
        if matches!(wait(value, FENCE_WAIT_MS), u64::MAX | ring::WAIT_REMOVED) {
            ok = completed() >= value;
            break;
        }
        stall.tick(|| detail(None));
    }
    stall.end(|| detail(Some(ok)));
    super::prof::done(super::prof::Ev::FenceWait, t, 0);
    crate::bstats::add(crate::bstats::col::FW, 1);
    timer.stop(cause);
    ok
}

/// A fence wait's [`crate::stall`] detail: the fence, the last completed one, the wait's cause
/// (its boundary column), where the lock was, and where the wait is (`Some(ok)`: it ended).
fn fence_detail(
    value: u64,
    completed: u64,
    cause: usize,
    lock: &str,
    ended: Option<bool>,
) -> String {
    format!(
        "fence {value}, completed {completed}, cause {}, {lock}, {}",
        crate::bstats::col::NAMES.get(cause).copied().unwrap_or("?"),
        match ended {
            None => "waiting",
            Some(true) => "done",
            Some(false) => "timed out",
        }
    )
}

/// Frames recorded ahead of the GPU with an asynchronous executor unless the swap chain
/// says otherwise (DXGI's default maximum frame latency).
pub const DEFAULT_FRAMES_IN_FLIGHT: u32 = 3;
/// Commands after which a pass end hands the batch to an asynchronous executor (a few
/// passes of a game frame; each hand-off ends in one Metal command buffer).
pub const ASYNC_BATCH_COMMANDS: u64 = 1024;
/// Longest single blocking fence wait (the waiting loops recheck in between).
const FENCE_WAIT_MS: u32 = 100;
/// Blocking fence waits before a wait gives up (with [`FENCE_WAIT_MS`]: 10 s).
const FENCE_WAITS: u32 = 100;

/// A dynamic buffer's busy region could not be waited for (the fence wait timed out), so the
/// map took a new region instead of reusing it: said once per process.
fn note_region_timeout() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "vmmate-d3d: a dynamic buffer's region was still in use after a timed-out fence wait; a new region was allocated"
        );
    });
}

/// Regions a dynamic buffer (or the pool) may make for busy ones after timed-out fence waits.
pub(crate) const DYN_TIMEOUT_REGIONS: usize = 4 * 32;

/// Bytes of regions a buffer (or the pool) may make for busy ones after timed-out waits.
pub(crate) const DYN_TIMEOUT_BYTES: usize = 256 << 20;

/// A map found every region busy and its fence wait timed out: whether to make a new region
/// of `len` bytes (said once). Not on a broken stream or with the executor gone (waits fail at
/// once there and nothing recorded is read any more: new regions would only pile up) nor past
/// [`DYN_TIMEOUT_REGIONS`] regions or [`DYN_TIMEOUT_BYTES`] (at least one): the region is reused
/// as before the check (said once).
pub(crate) fn grow_after_timeout(r: &Recorder, regions: usize, len: usize) -> bool {
    let cap = DYN_TIMEOUT_REGIONS
        .min(DYN_TIMEOUT_BYTES / len.max(1))
        .max(1);
    if !r.stream_broken() && regions < cap {
        note_region_timeout();
        return true;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "vmmate-d3d: a dynamic buffer's region was still in use after a timed-out fence wait; the executor is gone, the command stream is broken or the buffer is at its region cap, so it is reused"
        );
    });
    false
}

/// Index of the per-stage binding tables (only VS and PS are tracked so far).
/// Binding tables: vertex, pixel, geometry (sent only to a consumer that runs geometry
/// shaders, protocol 1.6), hull, domain (only to one that runs tessellation, 1.20).
const STAGES: usize = 5;
const VBS: usize = limits::VERTEX_BUFFERS as usize;
const CBS: usize = limits::CONSTANT_BUFFERS as usize;
const SRVS: usize = limits::SHADER_RESOURCES as usize;
const SAMPLERS: usize = limits::SAMPLERS as usize;
const RTS: usize = limits::RENDER_TARGETS as usize;
const UAVS: usize = limits::UAVS as usize;

fn stage_index(s: ShaderStage) -> Option<usize> {
    match s {
        ShaderStage::Vertex => Some(0),
        ShaderStage::Pixel => Some(1),
        ShaderStage::Geometry => Some(2),
        ShaderStage::Hull => Some(3),
        ShaderStage::Domain => Some(4),
        _ => None,
    }
}

fn stage_of(i: usize) -> ShaderStage {
    match i {
        0 => ShaderStage::Vertex,
        1 => ShaderStage::Pixel,
        2 => ShaderStage::Geometry,
        3 => ShaderStage::Hull,
        _ => ShaderStage::Domain,
    }
}

// ---------------------------------------------------------------- memory

/// A block of memory shared with the consumer (ring or upload heap), freed on drop.
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
    free: Option<unsafe fn(*mut u8, usize)>,
}

// SAFETY: plain memory; concurrent access is coordinated by the ring protocol (cursors,
// fences) and the recorder's owner (a lock).
unsafe impl Send for Mapping {}

const HOST_ALIGN: usize = 4096;
const HOST_PAGE_ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;

unsafe fn host_free(p: *mut u8, len: usize) {
    // SAFETY: allocated by `Mapping::host` with exactly this size and alignment.
    unsafe {
        std::alloc::dealloc(
            p,
            std::alloc::Layout::from_size_align_unchecked(len, HOST_ALIGN),
        )
    }
}

unsafe fn host_page_free(p: *mut u8, len: usize) {
    // SAFETY: allocated by `Mapping::host_page_aligned` with exactly this size and alignment.
    unsafe {
        std::alloc::dealloc(
            p,
            std::alloc::Layout::from_size_align_unchecked(len, HOST_PAGE_ALIGN),
        )
    }
}

impl Mapping {
    /// Zeroed, page-aligned process memory (tests, in-process use).
    pub fn host(len: usize) -> Option<Mapping> {
        let layout = std::alloc::Layout::from_size_align(len.max(1), HOST_ALIGN).ok()?;
        // SAFETY: nonzero size.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        (!ptr.is_null()).then_some(Mapping {
            ptr,
            len: len.max(1),
            free: Some(host_free),
        })
    }
    /// Zeroed process memory aligned to `BUFFER_MEMORY_ALIGN` (16 KiB) with page-multiple
    /// length (required by `Ext::BufferMemory` and Apple Silicon `newBufferWithBytesNoCopy`).
    pub fn host_page_aligned(len: usize) -> Option<Mapping> {
        let len = len.max(1).checked_next_multiple_of(HOST_PAGE_ALIGN)?;
        let layout = std::alloc::Layout::from_size_align(len, HOST_PAGE_ALIGN).ok()?;
        // SAFETY: nonzero size and power-of-two alignment.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        (!ptr.is_null()).then_some(Mapping {
            ptr,
            len,
            free: Some(host_page_free),
        })
    }
    /// Adopts `len` bytes at `ptr`, released with `free(ptr, len)` on drop.
    ///
    /// # Safety
    /// `ptr` must be valid for reads and writes of `len` bytes until `free` runs, and
    /// zero-initialized or initialized by the user before use.
    pub unsafe fn from_raw(ptr: *mut u8, len: usize, free: unsafe fn(*mut u8, usize)) -> Mapping {
        Mapping {
            ptr,
            len,
            free: Some(free),
        }
    }
    /// Borrows `len` bytes at `ptr` that someone else frees (guest memory the i686 side
    /// reserved); dropping the mapping leaves them alone.
    ///
    /// # Safety
    /// `ptr` must be valid for reads and writes of `len` bytes for the mapping's whole life.
    pub unsafe fn borrowed(ptr: *mut u8, len: usize) -> Mapping {
        Mapping {
            ptr,
            len,
            free: None,
        }
    }
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }
    /// The bytes. Only while nobody else writes them: for memory the consumer writes
    /// (readbacks), after the fence that covers the write has completed.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `len` bytes owned by this mapping (see `from_raw` / `host`); writers
        // are excluded by the caller as documented.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if let Some(f) = self.free {
            // SAFETY: contract of `from_raw` / `host`.
            unsafe { f(self.ptr, self.len) }
        }
    }
}

/// The upload heap's allocator (shared with the model-GPU test: `vmmate_gpucmd::upload`).
/// The executor may blit from a range in place until the fence after it completed.
type UploadHeap = vmmate_gpucmd::upload::HeapAlloc;

// ---------------------------------------------------------------- transport

/// The producer end plus its kick hook (kept apart from the state so commands can borrow
/// state arrays while being pushed).
struct Tx {
    /// Declared first: dropped before the producer and the mappings it may reference.
    kick: Kick,
    /// The asynchronous executor, when there is one: commits wake it and return.
    asynk: Option<Async>,
    /// The window of a Present committed since the last asynchronous kick.
    present_hwnd: u64,
    prod: Producer,
    broken: bool,
    /// A fence wait ended on `u64::MAX`: the executor is gone, so waits fail at once for good.
    gone: bool,
    commands: u64,
    kicks: u64,
    /// `commands` at the last kick: what an app Flush would hand the executor.
    kicked_commands: u64,
    /// Boundary counters: `commands` at the last commit, and the column the next fence wait
    /// is timed into (its cause; `FW_OTHER_NS` unless a caller says).
    committed_commands: u64,
    wait_cause: usize,
    /// A chunk recorder's records ([`chunk`]): pushes go there, nothing is committed.
    chunk: Option<chunk::Sink>,
    /// `VMMATE_GPU_KICK_ASYNC=1` with an asynchronous executor: a full ring wakes the executor
    /// and waits only for space ([`Tx::push_backpressure`]), never for the whole drain.
    backpressure: bool,
    /// How long that wait polls without executor progress before it falls back to synchronous
    /// kicks.
    backpressure_max: std::time::Duration,
    /// Consecutive space waits that fell back; at [`BACKPRESSURE_FALLBACKS`] back-pressure is
    /// turned off for this recorder (a dead asynchronous executor would cost every later full
    /// ring the whole wait; one slow record, a huge pipeline compile, does not).
    fallback_streak: u32,
    /// Kick counters (always on: plain adds under the recorder's lock).
    ks: KickStats,
    /// `VMMATE_RING_SPACE_WAIT=1` with an asynchronous executor: a full ring of any size waits
    /// for space ([`Tx::push_backpressure`]) and falls back to synchronous kicks only on an
    /// executor error or a GPU hang, never for slow progress (one compile can take seconds).
    space_wait: bool,
    /// Its counters, added to the `kickstats:` line while it is on.
    ss: SpaceStats,
    /// G21 (`VMMATE_D3D_WAIT_WORD`, [`wait_word`]): a ring wait sleeps on the read cursor in the
    /// executor's wait (`vmmate_gpucmd::ring::WAIT_READ`) when the consumer wakes it, instead
    /// of yielding and sleeping 100 us at a time.
    wait_word: bool,
    /// Its reserve before the lock ([`RingReserve`]): set with an asynchronous executor while
    /// the switch is on; each push stores the write position in it.
    reserve: Option<std::sync::Arc<RingReserve>>,
    /// Space waits begun and their checks (every 64 polls): tests wait on these, not a clock.
    #[cfg(test)]
    space_probe: std::sync::Arc<[std::sync::atomic::AtomicU64; 2]>,
}

/// `VMMATE_RING_SPACE_WAIT=1`'s counters: space waits, their total and longest time, and the
/// fallbacks to synchronous kicks by cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpaceStats {
    pub waits: u64,
    pub wait_ns: u64,
    pub wait_max_ns: u64,
    pub fallback_error: u64,
    pub fallback_hung: u64,
    /// The executor is gone (a dead GPU process: its waits return u64::MAX).
    pub fallback_gone: u64,
    /// The unlocked twin of `waits`/`wait_ns`/`wait_max_ns`: waits for ring space before the
    /// recorder lock was taken ([`reserve_ring`]).
    pub reserve_waits: u64,
    pub reserve_wait_ns: u64,
    pub reserve_wait_max_ns: u64,
    /// Present frame-latency waits that blocked with the recorder lock released (a reserve
    /// ticket, [`Recorder::end_unlocked`]), their total and longest time.
    pub present_waits: u64,
    pub present_wait_ns: u64,
    pub present_wait_max_ns: u64,
}

impl SpaceStats {
    /// The keys appended to the `kickstats:` line (times in milliseconds).
    pub fn keys(&self) -> String {
        format!(
            "space_waits={} space_wait_ms={} space_wait_max_ms={} fallback_error={} fallback_hung={} fallback_gone={} reserve_waits={} reserve_wait_ms={} reserve_wait_max_ms={} present_waits={} present_wait_ms={} present_wait_max_ms={}",
            self.waits,
            self.wait_ns / 1_000_000,
            self.wait_max_ns / 1_000_000,
            self.fallback_error,
            self.fallback_hung,
            self.fallback_gone,
            self.reserve_waits,
            self.reserve_wait_ns / 1_000_000,
            self.reserve_wait_max_ns / 1_000_000,
            self.present_waits,
            self.present_wait_ns / 1_000_000,
            self.present_wait_max_ns / 1_000_000
        )
    }
}

/// Bytes a D3D11 call should find free in the ring before it takes the recorder lock
/// ([`reserve_ring`]; a ring smaller than four times this uses a quarter of it). One draw
/// that re-sends a whole stage's inline constant buffers is 14 records of at most 4096 bytes
/// of constants plus their 8-byte header and slot words (about 57.5 KiB); creates and updates
/// stage anything above [`INLINE_MAX`] (4 KiB) in the heap, so a typical call writes far less.
/// It is a quarter of the executor's 256 KiB read-cursor step with the switch, so a waiter
/// resumes at the first publish that passes it with room for the next calls too.
pub const RESERVE_BYTES: u64 = 64 << 10;

/// A word on a 128-byte line of its own (the producer stores it on every push).
#[repr(align(128))]
struct Line(std::sync::atomic::AtomicU64);

/// `VMMATE_RING_SPACE_WAIT=1`'s reserve before the lock (docs/designs/gpu-kick-async.md): a
/// D3D11 call that will push checks the ring's room with no lock held and, when it is short,
/// waits for room there ([`reserve_ring`]), so other threads take the recorder lock meanwhile.
/// The call then records under the lock as before; a ring another thread filled since still
/// meets [`Tx::push_backpressure`]'s wait under the lock.
pub struct RingReserve {
    /// The producer's write position (pushed, published or not), stored after each push under
    /// the recorder lock (one Relaxed store; read cursor first, then this, in [`Self::free`]).
    tail: Line,
    /// The ring's published cursors and the consumer's status and hung words.
    cell: vmmate_gpucmd::SpaceCell,
    /// The executor's wait (`magic_gpu_wait`): `wait(0, 0) == u64::MAX` means it is gone; a
    /// heap ticket ([`Recorder::heap_ticket`]) waits through it.
    wait: SharedWait,
    /// Bytes a call should find free ([`RESERVE_BYTES`], at most a quarter ring).
    bytes: u64,
    /// Bytes the next draw's state pushes before it (its changed constants), as of the end of
    /// the last recorder scope ([`Recorder::publish_draw_need`]): a draw reserves at least that.
    draw_need: std::sync::atomic::AtomicU64,
    waits: std::sync::atomic::AtomicU64,
    wait_ns: std::sync::atomic::AtomicU64,
    wait_max_ns: std::sync::atomic::AtomicU64,
    /// [`SpaceStats::present_waits`] and its times (counted by the reserve's Present tickets).
    present_waits: std::sync::atomic::AtomicU64,
    present_wait_ns: std::sync::atomic::AtomicU64,
    present_wait_max_ns: std::sync::atomic::AtomicU64,
    /// [`Tx::wait_word`] as of [`Recorder::set_ring_reserve`].
    word: bool,
    /// Reserve waits begun and their checks (every 64 polls): tests wait on these.
    #[cfg(test)]
    probe: [std::sync::atomic::AtomicU64; 2],
}

impl RingReserve {
    /// [`Self::draw_need`]: what a draw passes [`reserve_ring`] as `need`.
    pub fn draw_need(&self) -> u64 {
        self.draw_need.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Bytes free in the ring as far as this thread can tell without the lock. The read cursor
    /// is loaded first: its Acquire load sees every push the consumer took, so the tail loaded
    /// after it is at least that far and the difference never underflows on a fresh value.
    fn free(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let read = self.cell.read();
        let tail = self.tail.0.load(Relaxed);
        self.cell
            .capacity()
            .saturating_sub(tail.saturating_sub(read))
    }

    /// Polls until the consumer's read cursor reaches `target` (a monotonic byte position, so
    /// no ABA: it only grows), with [`Tx::push_backpressure`]'s back-off and fallbacks: it
    /// gives up when the executor reports an error, its GPU hung or it is gone. True: room.
    fn wait_for(&self, target: u64, need: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.cell.read() >= target {
            return true;
        }
        let t = std::time::Instant::now();
        #[cfg(test)]
        self.probe[0].fetch_add(1, std::sync::atomic::Ordering::Release);
        let mut stall = crate::stall::begin(crate::stall::Kind::Reserve, false);
        let word = self.word && self.cell.read_wake();
        let mut spins = 0u32;
        let ok = loop {
            if self.cell.read() >= target {
                break true;
            }
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(64) || (word && spins > WAIT_SPINS) {
                stall.tick(|| self.detail(target, need, None));
                #[cfg(test)]
                self.probe[1].fetch_add(1, std::sync::atomic::Ordering::Release);
                if self.cell.consumer_status().is_some()
                    || self.cell.gpu_hung()
                    || (!word && (self.wait)(0, 0) == u64::MAX)
                {
                    break self.cell.read() >= target;
                }
            }
            if spins < WAIT_SPINS {
                std::hint::spin_loop();
            } else if word {
                if (self.wait)(ring::WAIT_READ | target, WAIT_WORD_MS) == u64::MAX {
                    break self.cell.read() >= target;
                }
            } else if spins < 1024 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
        };
        stall.end(|| self.detail(target, need, Some(ok)));
        let ns = t.elapsed().as_nanos() as u64;
        self.waits.fetch_add(1, Relaxed);
        self.wait_ns.fetch_add(ns, Relaxed);
        self.wait_max_ns.fetch_max(ns, Relaxed);
        ok
    }

    fn detail(&self, target: u64, need: u64, ended: Option<bool>) -> String {
        format!(
            "{need} bytes before the recorder lock, read {} of {target}, {}",
            self.cell.read(),
            match ended {
                None => "waiting",
                Some(true) => "room",
                Some(false) => "gave up (executor error, hung GPU or executor gone)",
            }
        )
    }

    /// Reserve waits begun and their checks so far (tests).
    #[cfg(test)]
    pub(crate) fn probe(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Acquire;
        (self.probe[0].load(Acquire), self.probe[1].load(Acquire))
    }
}

/// `VMMATE_RING_SPACE_WAIT=1`: before a D3D11 call that will push about `need` bytes takes the
/// recorder lock, waits with no lock held until the ring has [`RESERVE_BYTES`] (or `need`, if
/// more) free. Free space is read without the lock (the read cursor and the producer's stored
/// write position: two loads, the only cost when there is room). When it is short, everything
/// the wait counts on must be published: if the producer has pushed records it has not
/// published, `under_lock` (the face's lock scope around [`Recorder::reserve_target`]) takes
/// the lock once, publishes and wakes the executor, and names the read position to wait for;
/// the wait itself ([`RingReserve::wait_for`]) holds no lock. Nothing is recorded here, so no
/// call's state is half-updated while another thread holds the lock: each call still records
/// all its commands in one lock scope, in its own order.
pub fn reserve_ring(res: &RingReserve, need: u64, under_lock: impl FnOnce(u64) -> Option<u64>) {
    use std::sync::atomic::Ordering::Relaxed;
    let cap = res.cell.capacity();
    let need = need.max(res.bytes).min(cap);
    if res.free() >= need {
        return;
    }
    let tail = res.tail.0.load(Relaxed);
    let target = if res.cell.published() == tail {
        // every push is published (each commit wakes the executor): wait for it to take enough
        (tail + need).saturating_sub(cap)
    } else {
        match under_lock(need) {
            Some(t) => t,
            None => return,
        }
    };
    res.wait_for(target, need);
}

/// What [`with_heap_room`]'s unlocked heap wait already did before its create runs under the lock
/// ([`Recorder::heap_alloc`] reads it for the whole create).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapPrior {
    /// No unlocked heap wait (every path with the switch off).
    Nothing,
    /// [`Recorder::heap_ticket`]'s first full check ran (counted, pass ended, heap fenced): a
    /// full heap is not counted again, and a fence is submitted only for heap bytes allocated
    /// since (unfenced), not a second time for the same ones.
    Fenced,
    /// As `Fenced`, and the unlocked wait gave up (its 10 s bound, or the executor is gone): a
    /// full heap is not waited for again under the lock, so a create never waits twice; it
    /// gets what the locked wait's own give-up gives (no heap range, "upload heap exhausted").
    GaveUp,
}

/// Tries [`with_heap_room`] makes before a create takes the heap's locked wait as before.
const HEAP_ROOM_TRIES: u32 = 64;

/// The heap bytes a create stages ([`with_heap_room`]): uploads above [`INLINE_MAX`], each
/// rounded to [`HEAP_ALIGN`], at most [`HEAP_CHUNK`] in all.
pub fn heap_need(totals: impl IntoIterator<Item = usize>) -> u64 {
    totals
        .into_iter()
        .filter(|&t| t > INLINE_MAX)
        .map(|t| (t as u64).min(HEAP_CHUNK).next_multiple_of(HEAP_ALIGN))
        .fold(0u64, u64::saturating_add)
        .min(HEAP_CHUNK)
}

/// `VMMATE_RING_SPACE_WAIT=1`: a create that stages `need` bytes of initial data in the upload
/// heap waits for heap room with the recorder lock released (F3's ticket pattern,
/// docs/designs/d3d-unlocked-wait.md). `rec` is the face's lock scope. Under it,
/// [`Recorder::heap_ticket`] runs first, before `f` changes anything: with room (or with the
/// switch off) `f` runs in the same scope; with a full heap the scope ends with a ticket for the
/// oldest heap fence, `wait` waits on it unlocked, and the scope is taken again. After
/// [`HEAP_ROOM_TRIES`] tries `f` runs under the lock, where the heap's own (locked) wait still
/// applies; after a wait that gave up (timeout, executor gone) `f` runs under the lock without
/// a second heap wait ([`HeapPrior::GaveUp`]). A hung GPU gets no ticket: `f` runs at once.
pub fn with_heap_room<R>(
    need: u64,
    f: impl FnOnce(&mut Recorder) -> R,
    mut rec: impl FnMut(
        &mut dyn FnMut(&mut Recorder) -> Result<R, FenceTicket>,
    ) -> Option<Result<R, FenceTicket>>,
    wait: impl Fn(&FenceTicket) -> bool,
) -> Option<R> {
    let mut f = Some(f);
    let mut check = Some(true);
    let mut prior = HeapPrior::Fenced;
    let mut tries = 0;
    loop {
        let first = check;
        let out = rec(&mut |r| {
            if let Some(first) = first
                && let Some(t) = r.heap_ticket(need, first)
            {
                return Err(t);
            }
            if first == Some(true) {
                return Ok((f.take().expect("a create runs once"))(r));
            }
            // every scope after an unlocked wait (a retry whose check gave no ticket, or the
            // fallback): the first full check's work is done
            r.heap_prior = prior;
            let v = (f.take().expect("a create runs once"))(r);
            r.heap_prior = HeapPrior::Nothing;
            Ok(v)
        })?;
        match out {
            Ok(v) => return Some(v),
            Err(t) => {
                tries += 1;
                let waited = wait(&t);
                if !waited {
                    prior = HeapPrior::GaveUp;
                }
                check = (waited && tries < HEAP_ROOM_TRIES).then_some(false);
            }
        }
    }
}

/// How the app thread handed work to the executor (KA1): always counted, reported in one
/// `kickstats:` line when the device goes away (and every 4096 kicks with
/// `VMMATE_BOUNDARY_STATS=1`). The vmmate-bstats table has no free column, so these live here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KickStats {
    /// Synchronous kicks (`magic_gpu_kick`: returns once everything committed was executed)
    /// and the app thread's time in them.
    pub sync: u64,
    pub sync_wait_ns: u64,
    /// Asynchronous kicks (`magic_gpu_kick_async`: a wake, returns at once).
    pub async_kicks: u64,
    /// Pushes that found the ring full with back-pressure on, the time they waited for space,
    /// and the waits that gave up and fell back to synchronous kicks.
    pub ring_full: u64,
    pub ring_full_wait_ns: u64,
    pub ring_full_fallbacks: u64,
}

impl KickStats {
    /// One `key=value` line (`grep kickstats:` in the engine log; one per device and process).
    pub fn line(&self) -> String {
        format!(
            "kickstats: sync={} sync_wait_us={} async={} ring_full={} ring_full_wait_us={} fallbacks={}",
            self.sync,
            self.sync_wait_ns / 1000,
            self.async_kicks,
            self.ring_full,
            self.ring_full_wait_ns / 1000,
            self.ring_full_fallbacks
        )
    }
}

impl Drop for Tx {
    fn drop(&mut self) {
        if self.ks.sync + self.ks.async_kicks > 0 {
            eprintln!("vmmate-d3d: {}", self.kick_line());
        }
    }
}

impl Tx {
    /// The `kickstats:` line: [`KickStats::line`], plus [`SpaceStats::keys`] while
    /// `VMMATE_RING_SPACE_WAIT=1` is on.
    fn kick_line(&self) -> String {
        if !self.space_wait {
            return self.ks.line();
        }
        format!("{} {}", self.ks.line(), self.space_stats().keys())
    }
    /// [`Tx::ss`] with the reserve's counters.
    fn space_stats(&self) -> SpaceStats {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(res) = &self.reserve else {
            return self.ss;
        };
        SpaceStats {
            reserve_waits: res.waits.load(Relaxed),
            reserve_wait_ns: res.wait_ns.load(Relaxed),
            reserve_wait_max_ns: res.wait_max_ns.load(Relaxed),
            present_waits: res.present_waits.load(Relaxed),
            present_wait_ns: res.present_wait_ns.load(Relaxed),
            present_wait_max_ns: res.present_wait_max_ns.load(Relaxed),
            ..self.ss
        }
    }
    /// A record went into the ring: the reserve's copy of the write position follows it.
    #[inline]
    fn pushed(&mut self) {
        self.commands += 1;
        if let Some(res) = &self.reserve {
            res.tail
                .0
                .store(self.prod.written(), std::sync::atomic::Ordering::Relaxed);
        }
    }
    /// [`Producer::commit`], counting the commands and bytes it publishes (boundary counters).
    fn commit(&mut self) -> bool {
        if self.chunk.is_some() {
            return false;
        }
        if crate::bstats::on() {
            use crate::bstats::{add, col};
            add(col::RING_BYTES, self.prod.unpublished_bytes());
            add(col::CMDS, self.commands - self.committed_commands);
            self.committed_commands = self.commands;
        }
        self.prod.commit()
    }

    fn kick(&mut self) {
        if self.chunk.is_some() {
            return;
        }
        self.kicks += 1;
        self.kicked_commands = self.commands;
        let t = super::prof::start();
        let w = std::time::Instant::now();
        (self.kick)();
        self.ks.sync += 1;
        self.ks.sync_wait_ns += w.elapsed().as_nanos() as u64;
        super::prof::done(super::prof::Ev::Kick, t, 0);
        self.note_kick();
    }
    /// Wakes the asynchronous executor for what was committed (returns at once); false
    /// without one.
    fn wake(&mut self) -> bool {
        let Some(a) = self.asynk.as_mut() else {
            return false;
        };
        self.kicks += 1;
        self.kicked_commands = self.commands;
        let t = super::prof::start();
        (a.kick)(std::mem::take(&mut self.present_hwnd));
        super::prof::done(super::prof::Ev::Kick, t, 0);
        self.ks.async_kicks += 1;
        self.note_kick();
        true
    }
    /// Publishes what was pushed and hands it to the executor: wakes an asynchronous
    /// one (returns at once), or runs a synchronous kick.
    fn commit_kick(&mut self) {
        if !self.commit() {
            return;
        }
        if !self.wake() {
            self.kick();
        }
    }
    /// The periodic `kickstats:` line (boundary counters on, every 4096 kicks).
    fn note_kick(&self) {
        if (self.ks.sync + self.ks.async_kicks).is_multiple_of(4096) && crate::bstats::on() {
            eprintln!("vmmate-d3d: {}", self.kick_line());
        }
    }
    /// A full ring with back-pressure: publishes what was pushed, wakes the executor and
    /// waits until it consumed enough for `cmd` (it publishes its read cursor every
    /// [`vmmate_gpucmd::Consumer::set_release_every`] bytes), instead of a synchronous kick
    /// that returns only once the whole ring was executed. Everything committed stays in
    /// order: the executor takes the ring front to back, and nothing else changes. Gives up
    /// when the executor took nothing for [`Tx::backpressure_max`] (a busy one, e.g. compiling
    /// a first frame's shaders, keeps its progress word moving) or reports an error; the
    /// caller then kicks synchronously, as before. With [`Tx::space_wait`] it gives up only when
    /// the executor reports an error, its GPU hung or it is gone (its wait returns u64::MAX).
    fn push_backpressure<C: Command + ?Sized>(
        &mut self,
        cmd: &C,
        stall: &mut crate::stall::Wait,
    ) -> Result<(), PushError> {
        let t = std::time::Instant::now();
        self.ks.ring_full += 1;
        self.commit();
        self.wake();
        #[cfg(test)]
        self.space_probe[0].fetch_add(1, std::sync::atomic::Ordering::Release);
        let mut r = Err(PushError::Full);
        let mut spins = 0u32;
        let (mut progress, mut moved) = (self.prod.consumer_progress(), t);
        let word = self.wait_word && self.prod.read_wake();
        let mut seen = if word { self.prod.consumer_read() } else { 0 };
        while r == Err(PushError::Full) {
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(64) || (word && spins > WAIT_SPINS) {
                stall.tick(|| format!("opcode {:#x}, back-pressure", cmd.opcode()));
                let now = std::time::Instant::now();
                let p = self.prod.consumer_progress();
                if p != progress {
                    (progress, moved) = (p, now);
                }
                #[cfg(test)]
                self.space_probe[1].fetch_add(1, std::sync::atomic::Ordering::Release);
                if self.space_wait {
                    let why = if self.prod.consumer_status().is_some() {
                        Some(&mut self.ss.fallback_error)
                    } else if self.prod.gpu_hung() {
                        Some(&mut self.ss.fallback_hung)
                    } else if !word
                        && self
                            .asynk
                            .as_mut()
                            .is_some_and(|a| (a.wait)(0, 0) == u64::MAX)
                    {
                        Some(&mut self.ss.fallback_gone)
                    } else {
                        None
                    };
                    if let Some(n) = why {
                        *n += 1;
                        break;
                    }
                } else if self.prod.consumer_status().is_some()
                    || now.duration_since(moved) >= self.backpressure_max
                {
                    self.backpressure_fell_back();
                    break;
                }
            }
            if spins < WAIT_SPINS {
                std::hint::spin_loop();
            } else if word {
                // any progress past what the failed push saw: the executor publishes its read
                // cursor in steps, and each step may make room
                let target = ring::WAIT_READ | (seen + 1);
                if self
                    .asynk
                    .as_mut()
                    .is_some_and(|a| (a.wait)(target, WAIT_WORD_MS) == u64::MAX)
                {
                    if self.space_wait {
                        self.ss.fallback_gone += 1;
                    } else {
                        self.backpressure_fell_back();
                    }
                    break;
                }
            } else if spins < 1024 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
            if word {
                seen = self.prod.consumer_read();
            }
            r = self.prod.try_push(cmd);
        }
        let ns = t.elapsed().as_nanos() as u64;
        self.ks.ring_full_wait_ns += ns;
        if self.space_wait {
            self.ss.waits += 1;
            self.ss.wait_ns += ns;
            self.ss.wait_max_ns = self.ss.wait_max_ns.max(ns);
        }
        if r.is_ok() {
            self.fallback_streak = 0;
        }
        r
    }
    /// A KA1 back-pressure wait gave up: counted, and after [`BACKPRESSURE_FALLBACKS`] in a row
    /// full rings kick synchronously.
    fn backpressure_fell_back(&mut self) {
        self.ks.ring_full_fallbacks += 1;
        self.fallback_streak += 1;
        if self.fallback_streak >= BACKPRESSURE_FALLBACKS {
            self.backpressure = false;
            eprintln!(
                "vmmate-d3d: GPU executor took nothing for {:?} {} times in a row: \
                 full rings kick synchronously from now on",
                self.backpressure_max, self.fallback_streak
            );
        }
    }

    /// Blocks until fence `value` completed (asynchronous executor: no kicks needed, the
    /// work was handed over at its submission). `None` without an asynchronous executor;
    /// `Some(false)` if it timed out, the device was removed, or the executor is gone.
    fn wait_async(&mut self, value: u64) -> Option<bool> {
        if let Some(c) = self.chunk.as_mut() {
            c.spoil("a fence wait");
            return Some(false);
        }
        let a = self.asynk.as_mut()?;
        if self.prod.completed_fence() >= value {
            return Some(true);
        }
        let t = super::prof::start();
        let timer = crate::bstats::Timer::start();
        let mut stall = crate::stall::begin(crate::stall::Kind::Fence, true);
        let mut ok = false;
        for _ in 0..FENCE_WAITS {
            if self.prod.completed_fence() >= value {
                ok = true;
                break;
            }
            if self.broken {
                ok = self.prod.completed_fence() >= value;
                break;
            }
            match (a.wait)(value, FENCE_WAIT_MS) {
                u64::MAX => {
                    self.gone = true;
                    ok = self.prod.completed_fence() >= value;
                    break;
                }
                ring::WAIT_REMOVED => {
                    ok = self.prod.completed_fence() >= value;
                    break;
                }
                _ => {}
            }
            stall.tick(|| {
                fence_detail(
                    value,
                    self.prod.completed_fence(),
                    self.wait_cause,
                    "under the recorder lock",
                    None,
                )
            });
        }
        stall.end(|| {
            fence_detail(
                value,
                self.prod.completed_fence(),
                self.wait_cause,
                "under the recorder lock",
                Some(ok),
            )
        });
        super::prof::done(super::prof::Ev::FenceWait, t, 0);
        crate::bstats::add(crate::bstats::col::FW, 1);
        timer.stop(self.wait_cause);
        Some(ok)
    }
    fn push<C: Command + ?Sized>(&mut self, cmd: &C) {
        if self.broken {
            return;
        }
        if let Some(c) = self.chunk.as_mut() {
            c.push(cmd);
            self.commands += 1;
            return;
        }
        let mut r = self.prod.try_push(cmd);
        if r != Err(PushError::Full) {
            match r {
                Ok(()) => self.pushed(),
                Err(e) => self.stopped(e, cmd.opcode()),
            }
            return;
        }
        let mut stall = crate::stall::begin(crate::stall::Kind::Ring, true);
        // BET-STALL: the whole wait for ring room, back-pressure and synchronous kicks alike
        crate::bstats::add(crate::bstats::col::RING_FULL, 1);
        let full = crate::bstats::Timer::start();
        if (self.backpressure || self.space_wait) && self.asynk.is_some() {
            r = self.push_backpressure(cmd, &mut stall);
        }
        let mut waits = 0;
        while r == Err(PushError::Full) && waits < WAIT_LIMIT {
            self.commit();
            self.kick();
            if waits > 64 {
                std::thread::yield_now();
            }
            waits += 1;
            r = self.prod.try_push(cmd);
            stall.tick(|| format!("opcode {:#x}, {waits} synchronous kicks", cmd.opcode()));
        }
        full.stop(crate::bstats::col::RING_FULL_NS);
        stall.end(|| {
            format!(
                "opcode {:#x}, {} synchronous kicks after back-pressure, {}",
                cmd.opcode(),
                waits,
                if r.is_ok() { "pushed" } else { "gave up" }
            )
        });
        match r {
            Ok(()) => self.pushed(),
            Err(e) => self.stopped(e, cmd.opcode()),
        }
    }

    /// A push that could not be made: the stream is broken from now on.
    fn stopped(&mut self, e: PushError, opcode: u16) {
        eprintln!("vmmate-d3d: GPU command stream stopped ({e:?} on opcode {opcode:#x})");
        self.broken = true;
    }
}

// ---------------------------------------------------------------- public helper types

/// Rows of bytes to upload: `rows` rows of `row_bytes`, `src_pitch` apart in `src`.
#[derive(Clone, Copy, Debug)]
pub struct Upload<'a> {
    pub src: &'a [u8],
    pub src_pitch: usize,
    pub row_bytes: usize,
    pub rows: usize,
    /// Texel rows per data row (4 for block-compressed formats, else 1).
    pub block: u32,
}

impl<'a> Upload<'a> {
    /// A plain byte range (buffers, shader bytecode).
    pub fn bytes(src: &'a [u8]) -> Self {
        Upload {
            src,
            src_pitch: src.len(),
            row_bytes: src.len(),
            rows: 1,
            block: 1,
        }
    }
    pub(crate) fn total(&self) -> Option<usize> {
        self.row_bytes.checked_mul(self.rows)
    }
}

/// A 3D upload: `slices` slices shaped like `slice` (its `rows` rows of `row_bytes`,
/// `src_pitch` apart), `depth_pitch` apart in `slice.src` (which starts at slice 0).
#[derive(Clone, Copy, Debug)]
pub struct Volume<'a> {
    pub slice: Upload<'a>,
    pub slices: usize,
    pub depth_pitch: usize,
}

impl<'a> Volume<'a> {
    /// One slice (1D/2D data).
    pub fn flat(slice: Upload<'a>) -> Self {
        Volume {
            slice,
            slices: 1,
            depth_pitch: 0,
        }
    }
    /// Tightly packed bytes of one slice.
    fn slice_bytes(&self) -> Option<usize> {
        self.slice.total()
    }
    pub(crate) fn total(&self) -> Option<usize> {
        self.slice.total()?.checked_mul(self.slices)
    }
    /// The source bytes cover every row of every slice (a flat volume: every row).
    fn valid(&self) -> bool {
        let s = &self.slice;
        if self.slices == 0 || s.rows == 0 {
            return true;
        }
        (s.rows - 1)
            .checked_mul(s.src_pitch)
            .and_then(|n| n.checked_add(s.row_bytes))
            .and_then(|n| {
                (self.slices - 1)
                    .checked_mul(self.depth_pitch)?
                    .checked_add(n)
            })
            .is_some_and(|need| s.src.len() >= need)
    }
    /// Already in wire layout (rows and slices back to back).
    fn tight(&self) -> bool {
        let s = &self.slice;
        (s.rows <= 1 || s.src_pitch == s.row_bytes)
            && (self.slices <= 1 || Some(self.depth_pitch) == self.slice_bytes())
    }
    /// Source offsets of every data row, slice-major.
    fn rows(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.slices).flat_map(move |z| {
            (0..self.slice.rows).map(move |r| z * self.depth_pitch + r * self.slice.src_pitch)
        })
    }
}

/// One subresource to read back, and the layout the caller wants it in: `slices` slices
/// of `rows` data rows of `row_bytes` (tightly packed in the heap). `extent` is the
/// subresource's full box in texels; `block` texel rows per data row (4 for BC formats).
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub resource: u32,
    pub subresource: u32,
    pub extent: Box3,
    pub row_bytes: usize,
    pub rows: usize,
    pub slices: usize,
    pub block: u32,
}

/// A render-target or depth-stencil binding: view id, its (resolved) DXGI format and the
/// sample count of its resource.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub view: u32,
    pub format: u32,
    pub samples: u32,
}

/// Shaders and pipeline states used by [`Recorder::clear_rects`].
#[derive(Clone, Copy, Debug)]
pub struct RectClearObjects {
    vs: u32,
    vs_layered: u32,
    ps_float: u32,
    ps_uint: u32,
    ps_sint: u32,
    raster: u32,
    depth: [u32; 3],
    no_depth: u32,
}

/// What [`Recorder::clear_rects`] writes into the cleared rectangles.
#[derive(Clone, Copy, Debug)]
pub enum RectClear {
    Color { value: [u32; 4], kind: ColorKind },
    Depth { flags: u32, depth: f32, stencil: u8 },
}

/// DXGI_FORMAT_A8_UNORM (`format::A8_UNORM`).
const A8_UNORM: u32 = 65;

/// A device's A8_UNORM textures stored as R8 (`format::a8_as_r8`), by bind flag: the exposure
/// vmmate-d3d logs per device (its first such texture, a summary at release), so an A/B of
/// `VMMATE_D3D_A8_R8` names the apps it touched. `device`: the number the first line gave.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct A8Exposure {
    pub device: u32,
    pub textures: u64,
    pub rt: u64,
    pub uav: u64,
    pub srv: u64,
}

/// A device's `a8-r8 summary` line (scripts/d3d_evidence.py's rule): its Display writes the line
/// without allocating, so the process-detach path (vmmate-d3d com/a8_detach.rs) can format it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct A8Summary {
    pub exposure: A8Exposure,
    pub derived_blends: u64,
    pub refused_draws: u64,
}

impl std::fmt::Display for A8Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let e = self.exposure;
        write!(
            f,
            "a8-r8 summary device={} textures={} rt={} uav={} srv={} derived_blends={} refused_draws={}",
            e.device, e.textures, e.rt, e.uav, e.srv, self.derived_blends, self.refused_draws
        )
    }
}

/// Textures with the UAV bind flag a device logs one line each for ([`a8_uav_line`]).
pub const A8_UAV_LINES: u64 = 16;

/// An A8_UNORM texture's shape, for [`a8_uav_line`]: `depth` 0 for 1D and 2D textures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct A8Texture {
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mips: u32,
    pub array: u32,
    pub misc: u32,
}

/// The line device `device` logs for its `nth` (1-based) A8_UNORM texture with the UAV bind flag
/// (0x80) `t`: one per texture up to [`A8_UAV_LINES`], then one line saying the rest are not
/// logged, then nothing. None for a texture without the UAV flag. Logged at creation, so the
/// answer does not depend on the app releasing its device (FFXV exits without).
pub fn a8_uav_line(device: u32, nth: u64, t: &A8Texture) -> Option<String> {
    if t.bind & 0x80 == 0 || nth == 0 || nth > A8_UAV_LINES + 1 {
        return None;
    }
    if nth > A8_UAV_LINES {
        return Some(format!(
            "a8-r8 device={device} more A8_UNORM textures with UAV binding: not logged (first {A8_UAV_LINES} shown)"
        ));
    }
    let size = if t.depth == 0 {
        format!("{}x{}", t.width, t.height)
    } else {
        format!("{}x{}x{}", t.width, t.height, t.depth)
    };
    Some(format!(
        "a8-r8 device={device} A8_UNORM texture with UAV binding: bind {:#x}, {size}, mips {}, array {}, misc {:#x}",
        t.bind, t.mips, t.array, t.misc
    ))
}

/// FNV-1a 64 of a shader's bytecode: the hash in `VMMATE_D3D_DUMP`'s file names
/// (`cs-<hash>.dxbc`).
pub fn dump_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The line a dispatch logs the first time compute shader `dxbc` (hash `hash`) runs with
/// an A8_UNORM texture stored as R8 (shape `t`) bound at UAV slot `slot`:
/// `a8-r8 device=<n> dispatch cs-<hash> u<slot>: <w>x<h>[x<d>], mips <m>, array <a>;
/// dcl_uav_typed_<dim> (<x>,<y>,<z>,<w>); stores <none|scalar|float4|mixed>`. The declaration is the
/// shader's `dcl_uav_typed` of that slot as disassemblers print it (`none` when it declares
/// none); `stores` sorts its `store_uav_typed` to the slot by value: `scalar` replicates one
/// component (`r0.xxxx`), `float4` writes its own .w.
pub fn a8_dispatch_line(device: u32, hash: u64, slot: u32, t: &A8Texture, dxbc: &[u8]) -> String {
    use vmmate_dxbc::program::Select;
    let size = if t.depth == 0 {
        format!("{}x{}", t.width, t.height)
    } else {
        format!("{}x{}x{}", t.width, t.height, t.depth)
    };
    let program = vmmate_dxbc::Container::parse(dxbc)
        .ok()
        .and_then(|c| {
            c.program()
                .and_then(|p| vmmate_dxbc::program::decode(p).ok())
        })
        .unwrap_or_default();
    let names = |r: u32| -> String {
        (0..4)
            .map(|i| match (r >> (4 * i)) & 0xf {
                1 => "unorm",
                2 => "snorm",
                3 => "sint",
                4 => "uint",
                5 => "float",
                6 => "mixed",
                7 => "double",
                8 => "continued",
                9 => "unused",
                _ => "?",
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let slot_of = |i: &vmmate_dxbc::program::Instruction| {
        i.operands
            .first()
            .and_then(|o| o.indices.first())
            .map(|x| x.imm)
    };
    let mut decl = String::from("dcl_uav_typed none");
    let (mut scalar, mut float4) = (false, false);
    for i in &program {
        if slot_of(i) != Some(u64::from(slot)) {
            continue;
        }
        match i.op.name {
            "dcl_unordered_access_view_typed" => {
                let dim = match i.controls & 0x1f {
                    1 => "buffer",
                    2 => "texture1d",
                    3 => "texture2d",
                    4 => "texture2dms",
                    5 => "texture3d",
                    6 => "texturecube",
                    7 => "texture1darray",
                    8 => "texture2darray",
                    9 => "texture2dmsarray",
                    10 => "texturecubearray",
                    _ => "unknown",
                };
                decl = format!(
                    "dcl_uav_typed_{dim} ({})",
                    names(i.raw.first().copied().unwrap_or(0))
                );
            }
            "store_uav_typed" => {
                let one = i.operands.get(2).is_some_and(|v| match v.select {
                    Select::Swizzle(s) => s.iter().all(|&c| c == s[0]),
                    Select::Select1(_) => true,
                    Select::None => v.imm.windows(2).all(|w| w[0] == w[1]),
                    Select::Mask(_) => false,
                });
                scalar |= one;
                float4 |= !one;
            }
            _ => {}
        }
    }
    let stores = match (scalar, float4) {
        (false, false) => "none",
        (true, false) => "scalar",
        (false, true) => "float4",
        (true, true) => "mixed",
    };
    format!(
        "a8-r8 device={device} dispatch cs-{hash:016x} u{slot}: {size}, mips {}, array {}; {decl}; stores {stores}",
        t.mips, t.array
    )
}

/// A blend state fitted to A8_UNORM render targets stored as R8 ((`format::a8_as_r8`)): bit n of `a8`
/// set = target n is one. Its attachment keeps only red, which holds the alpha, so on those
/// targets
/// - the write mask's alpha bit becomes the red bit and R, G and B write nothing;
/// - the colour blend takes the alpha blend's factors and operation, with alpha factors read
///   from red where the attachment holds them: DEST_ALPHA becomes DEST_COLOR, SRC_ALPHA_SAT
///   (alpha's factor 1) ONE, BLEND_FACTOR the constant's alpha (`blend_ext`); SRC_ALPHA stays,
///   since the pixel function keeps alpha in .w;
/// - with `ext` (a consumer of `vmmate_gpucmd::MINOR_BLEND_EXT`) the mask carries
///   `blend_ext::ALPHA_TO_RED`, so the pixel function (DXBC or DXIL) writes alpha into red.
///   Without `ext` (an older consumer) the pixel function still writes red, and BLEND_FACTOR
///   stays (the constant's red), but the derived state applies all the same: red is written
///   through the alpha bit of the app's mask and blended with the alpha factors and operation.
///   That is not the pre-switch draw (the app's colour blend and mask on red); producer and
///   executor ship together, so only a mixed install sees it.
///
/// The result has independent blending on (targets copied from target 0 when it was off).
/// None when `a8` is 0 (the state is used as is). Err(class) refuses the draw: a logic op
/// (D3D11.1 allows it on UINT targets only) or dual-source blending (its second source would
/// need the same swap) with an A8 target bound.
///
/// Prior art: DXVK 2.0 (8d1b9ec, "Fix blending with A8 render targets") renders A8 as R8
/// with an output swizzle and moves the alpha blend to colour (`remapAlphaToColorBlendFactor`:
/// SRC_ALPHA to SRC_COLOR, DST_ALPHA to DST_COLOR, SRC_ALPHA_SATURATE to ONE, CONSTANT_COLOR to
/// CONSTANT_ALPHA). vkd3d-proton 2.10 uses VK_KHR_maintenance5's native A8_UNORM. No Apple GPU
/// renders A8Unorm, so this follows DXVK, but the pixel function keeps alpha in .w as well:
/// SRC_ALPHA needs no remap, and an older executor still blends with the true alpha.
pub fn a8_blend(
    desc: &vmmate_gpucmd::cmd::BlendDesc,
    a8: u8,
    logic_op: bool,
    ext: bool,
) -> Result<Option<vmmate_gpucmd::cmd::BlendDesc>, &'static str> {
    use vmmate_gpucmd::cmd::blend_ext;
    if a8 == 0 {
        return Ok(None);
    }
    if logic_op {
        return Err("a logic op");
    }
    let mut out = *desc;
    if !desc.independent_blend {
        out.targets = [desc.targets[0]; 8];
    }
    out.independent_blend = true;
    let t0 = out.targets[0];
    if t0.enable
        && [t0.src, t0.dst, t0.src_alpha, t0.dst_alpha]
            .iter()
            .any(|f| (16..=19).contains(f))
    {
        return Err("dual-source blending");
    }
    let factor = |f: u8| match f {
        3 => 5,  // SRC_COLOR on alpha is SRC_ALPHA
        4 => 6,  // INV_SRC_COLOR
        7 => 9,  // DEST_ALPHA: red holds it
        8 => 10, // INV_DEST_ALPHA
        11 => 2, // SRC_ALPHA_SAT is 1 for alpha
        14 if ext => blend_ext::BLEND_FACTOR_ALPHA,
        15 if ext => blend_ext::INV_BLEND_FACTOR_ALPHA,
        f => f,
    };
    for (n, t) in out.targets.iter_mut().enumerate() {
        if a8 & (1 << n) == 0 {
            continue;
        }
        let mut mask = u8::from(t.write_mask & 8 != 0);
        if ext {
            mask |= blend_ext::ALPHA_TO_RED;
        }
        t.write_mask = mask;
        if t.enable {
            t.src = factor(t.src_alpha);
            t.dst = factor(t.dst_alpha);
            t.op = t.op_alpha;
        }
    }
    Ok(Some(out))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cb {
    buffer: u32,
    offset: u32,
    size: u32,
}

/// The contents of an inline constant buffer, and a version bumped by every update.
struct InlineCb {
    bytes: Vec<u8>,
    version: u64,
}

/// D3D11_BIND_CONSTANT_BUFFER.
const BIND_CONSTANT_BUFFER: u32 = 4;

/// Counters for tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub commands: u64,
    pub kicks: u64,
    pub fence: u64,
    pub broken: bool,
    /// Draws dropped because a stage the executor cannot run yet (geometry, hull,
    /// domain) was bound ([`Recorder::set_unexecuted_stage`]).
    pub skipped_draws: u64,
    /// Inline constant buffers: updates kept on the producer side, SetConstantBytes
    /// sent for them, and buffers turned back into normal ones.
    pub inline_updates: u64,
    pub inline_sends: u64,
    pub materialized: u64,
    /// Synchronous buffer readbacks (Map of a GPU-written buffer).
    pub buffer_readbacks: u64,
    /// Bytes buffer and texture updates carried (UpdateSubresource: what the app changed),
    /// and heap allocations that found the heap full and fenced for room.
    pub update_bytes: u64,
    pub heap_full_waits: u64,
    /// Producer memory retired behind a fence and not freed yet (bytes, regions), and the
    /// submissions `VMMATE_D3D11_RETIRE2` made for its budget.
    pub retired_bytes: u64,
    pub retired: u64,
    pub retire_flushes: u64,
    /// Waits for the oldest retired fence past `retire2::RETIRE_CAP`.
    pub retire_cap_waits: u64,
}

fn default_pso() -> PipelineState {
    PipelineState {
        sample_mask: u32::MAX,
        sample_count: 1,
        ..Default::default()
    }
}

fn default_dynamic() -> DynamicState {
    DynamicState {
        blend_factor: [1.0; 4],
        stencil_ref: 0,
    }
}

/// The bounding box (left, top, right, bottom) of DXGI dirty rectangles (left, top,
/// right, bottom; any order, possibly empty or outside) clipped to a `w` x `h` buffer:
/// what `Present1` reports as changed. None means "everything": no rectangles, or none
/// with any area inside the buffer.
pub fn dirty_bounds(rects: &[[i32; 4]], w: u32, h: u32) -> Option<[u32; 4]> {
    let (w, h) = (w.min(i32::MAX as u32) as i32, h.min(i32::MAX as u32) as i32);
    let mut acc: Option<[i32; 4]> = None;
    for &[l, t, r, b] in rects {
        let (l, t) = (l.clamp(0, w), t.clamp(0, h));
        let (r, b) = (r.clamp(0, w), b.clamp(0, h));
        if l >= r || t >= b {
            continue;
        }
        acc = Some(match acc {
            None => [l, t, r, b],
            Some(a) => [a[0].min(l), a[1].min(t), a[2].max(r), a[3].max(b)],
        });
    }
    acc.map(|a| a.map(|v| v as u32))
}

/// First and one-past-last index where `a` and `b` differ (`lo == hi` if equal).
fn diff_range<T: PartialEq>(a: &[T], b: &[T]) -> (usize, usize) {
    let lo = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len());
    if lo == a.len() {
        return (lo, lo);
    }
    let hi = a.len() - a.iter().zip(b).rev().position(|(x, y)| x != y).unwrap_or(0);
    (lo, hi)
}

/// [`diff_range`] behind a whole-slice comparison (a memcmp for plain-data slots): tables
/// that agree, the common case at a state exchange, cost no element-wise scan.
fn diff_eq<T: PartialEq>(a: &[T], b: &[T]) -> (usize, usize) {
    if a == b { (0, 0) } else { diff_range(a, b) }
}

/// A window of slots `[lo, hi)` that may differ from what the open pass was sent (empty when
/// `lo >= hi`). `sync` compares only inside it: emulated 32-bit apps paid ~30 us per draw for
/// comparing every slot of every stage (Heaven D3D11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dirty(u16, u16);

impl Dirty {
    const NONE: Dirty = Dirty(u16::MAX, 0);
    fn all(n: usize) -> Dirty {
        Dirty(0, n as u16)
    }
    fn add(&mut self, lo: usize, hi: usize) {
        if lo < hi {
            self.0 = self.0.min(lo as u16);
            self.1 = self.1.max(hi as u16);
        }
    }
}

/// [`diff_range`] restricted to `w` (everything outside it is known equal).
fn diff_window<T: PartialEq>(a: &[T], b: &[T], w: Dirty) -> (usize, usize) {
    let (l, h) = (w.0 as usize, (w.1 as usize).min(a.len()));
    if l >= h {
        return (0, 0);
    }
    let (lo, hi) = diff_range(&a[l..h], &b[l..h]);
    if lo < hi { (l + lo, l + hi) } else { (0, 0) }
}

// ---------------------------------------------------------------- holds

/// The immediate context's hold slots (`com::hold`): per slot the raw COM pointer the
/// context holds a reference on (0 = none) and that object's identity (`refs::identity`,
/// the reference tally's key), and the identities held with how many slots hold each.
/// The COM layer keeps the three in step under the recorder lock; the identities let a
/// release decision ask "does this context hold it?" without walking the slots. Only the
/// tests' cross-check of `refs::kept_of_device` reads them now (with `holds_lean` it builds them
/// from `ptrs`), so with `holds_lean` a slot change keeps the pointer alone.
#[derive(Default)]
pub struct Holds {
    pub ptrs: Vec<usize>,
    pub ids: Vec<usize>,
    pub set: crate::fasthash::FastMap<usize, u32>,
    /// With `lean_calls`: one bit per slot that holds a pointer (`held_in`).
    pub nz: Vec<u64>,
}

impl Holds {
    /// The pointer in slot `i` (0 when empty or past the end).
    pub fn get(&self, i: usize) -> usize {
        self.ptrs.get(i).copied().unwrap_or(0)
    }
    /// Slot `i` (< `len`, grown to `len` first) holds `ptr` with identity `id` now; returns
    /// the pointer it held (its reference is the caller's to give back).
    pub fn replace(&mut self, i: usize, len: usize, ptr: usize, id: usize) -> usize {
        if self.ptrs.len() < len {
            self.ptrs.resize(len, 0);
        }
        let Some(p) = self.ptrs.get_mut(i) else {
            return 0;
        };
        let old = std::mem::replace(p, ptr);
        if lean_calls() {
            if self.nz.len() < len.div_ceil(64) {
                self.nz.resize(len.div_ceil(64), 0);
            }
            if let Some(w) = self.nz.get_mut(i / 64) {
                let bit = 1u64 << (i % 64);
                if ptr != 0 { *w |= bit } else { *w &= !bit }
            }
        }
        if holds_lean() {
            return old;
        }
        if self.ids.len() < len {
            self.ids.resize(len, 0);
        }
        let Some(d) = self.ids.get_mut(i) else {
            return old;
        };
        let old_id = std::mem::replace(d, id);
        if old_id != 0
            && let Some(n) = self.set.get_mut(&old_id)
        {
            *n -= 1;
            if *n == 0 {
                self.set.remove(&old_id);
            }
        }
        if id != 0 {
            *self.set.entry(id).or_insert(0) += 1;
        }
        old
    }
    /// The slots in `lo..hi` that hold a pointer, from the bits `lean_calls` keeps.
    pub fn held_in(&self, lo: usize, hi: usize) -> impl Iterator<Item = usize> + '_ {
        (lo / 64..hi.div_ceil(64)).flat_map(move |w| {
            let mut bits = self.nz.get(w).copied().unwrap_or(0);
            if w == lo / 64 {
                bits &= u64::MAX << (lo % 64);
            }
            if w == hi / 64 {
                bits &= (1u64 << (hi % 64)).wrapping_sub(1);
            }
            std::iter::from_fn(move || {
                (bits != 0).then(|| {
                    let b = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    w * 64 + b
                })
            })
        })
    }
}

/// 0: not read yet; 1: off; 2: on.
static HOLDS_LEAN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_D3D_HOLDS_LEAN` (default on, `0` off, read once): `Holds`
/// keeps no identities.
/// Keeping them took about a fifth of FFXIV's D3D front time (two hash probes per changed
/// slot), and no product path reads them.
pub fn holds_lean() -> bool {
    #[cfg(test)]
    if let Some(v) = HOLDS_LEAN_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    once_default_on(&HOLDS_LEAN, "VMMATE_D3D_HOLDS_LEAN")
}

/// 0: not read yet; 1: off; 2: on.
static LEAN_CALLS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_D3D_LEAN_CALLS` (default on, `0` off, read once): every recorder scope reads
/// its diagnostic switches from one cached byte (`com::diag`), and `Holds` keeps a bit per
/// held slot so OMSetRenderTargets' hazard check visits the bound shader resources only.
pub fn lean_calls() -> bool {
    #[cfg(test)]
    if let Some(v) = LEAN_CALLS_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    once_default_on(&LEAN_CALLS, "VMMATE_D3D_LEAN_CALLS")
}

/// 0: not read yet; 1: off; 2: on.
static WAIT_WORD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_D3D_WAIT_WORD` (G21, default on, `0` off, read once): ring waits sleep on the read
/// cursor in the executor's wait ([`Recorder::set_wait_word`]).
pub fn wait_word() -> bool {
    once_default_on(&WAIT_WORD, "VMMATE_D3D_WAIT_WORD")
}

/// 0: not read yet; 1: off; 2: on.
static PERSIST_PASS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_D3D_PERSIST_PASS` (default off, `1` on, read once): keep graphics bindings
/// across `BeginPass` and keep the open pass alive across unbound Clear*/Discard when the
/// consumer advertises `MINOR_PERSIST_PASS` (1.40).
pub fn persist_pass() -> bool {
    #[cfg(test)]
    if let Some(v) = PERSIST_PASS_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    match PERSIST_PASS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {
            let v = std::env::var("VMMATE_D3D_PERSIST_PASS").is_ok_and(|v| v.trim() == "1");
            PERSIST_PASS.store(if v { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            v
        }
        m => m == 2,
    }
}

/// 0: not read yet; 1: off; 2: on.
static DYNCB_RING: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_D3D_DYNCB_RING` (default off, `1` on, read once): sub-allocate
/// dynamic constant buffers from per-device page-aligned slabs when the consumer advertises
/// `MINOR_CB_RANGE_SIZE` (1.41).
pub fn dyncb_ring() -> bool {
    #[cfg(test)]
    if let Some(v) = DYNCB_RING_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    match DYNCB_RING.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {
            let v = std::env::var("VMMATE_D3D_DYNCB_RING").is_ok_and(|v| v.trim() == "1");
            DYNCB_RING.store(if v { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            v
        }
        m => m == 2,
    }
}

#[cfg(test)]
thread_local! {
    /// This test thread's `dyncb_ring` (None: the process's).
    static DYNCB_RING_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Test-only thread-local override for [`dyncb_ring`].
#[cfg(test)]
pub fn set_dyncb_ring_for_test(on: Option<bool>) {
    DYNCB_RING_OVERRIDE.with(|c| c.set(on));
}

/// A default-on switch read once into `cell`: off only when `name` is exactly `0` (spaces
/// trimmed).
fn once_default_on(cell: &std::sync::atomic::AtomicU8, name: &str) -> bool {
    match cell.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {
            let v = std::env::var(name).map_or(true, |v| v.trim() != "0");
            cell.store(if v { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            v
        }
        m => m == 2,
    }
}

#[cfg(test)]
thread_local! {
    /// This test thread's `lean_calls` (None: the process's).
    static LEAN_CALLS_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Sets this test thread's `lean_calls` (None: the process's again).
#[cfg(test)]
pub fn set_lean_calls_for_test(on: Option<bool>) {
    LEAN_CALLS_OVERRIDE.with(|c| c.set(on));
}

#[cfg(test)]
thread_local! {
    /// This test thread's `holds_lean` (None: the process's).
    static HOLDS_LEAN_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Sets this test thread's `holds_lean` (None: the process's again).
#[cfg(test)]
pub fn set_holds_lean_for_test(on: Option<bool>) {
    HOLDS_LEAN_OVERRIDE.with(|c| c.set(on));
}

#[cfg(test)]
thread_local! {
    /// This test thread's `persist_pass` (None: the process's).
    static PERSIST_PASS_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Sets this test thread's `persist_pass` (None: the process's again).
#[cfg(test)]
pub fn set_persist_pass_for_test(on: Option<bool>) {
    PERSIST_PASS_OVERRIDE.with(|c| c.set(on));
}

// ---------------------------------------------------------------- recorder

/// Records one device's D3D11 work into a command ring. Not thread-safe by itself: the
/// device keeps it behind a lock (device creation methods and the immediate context
/// share it).
pub struct Recorder {
    /// The immediate context's references on bound objects (raw COM pointers, 0 = none),
    /// kept here so a binding call takes one lock. The COM layer owns
    /// the references: it AddRefs what it stores and releases what it takes out, after
    /// the lock.
    pub holds: Holds,
    tx: Tx,
    /// Declared after `tx`: the producer and the kick hook reference this memory.
    ring: Mapping,
    heap_mem: Mapping,
    heap: UploadHeap,
    next_id: u32,
    fence: u64,
    /// `tx.commands` right after the last fence: anything pushed since is not covered.
    fenced_commands: u64,
    /// Live shared textures without a keyed mutex this device created or opened: while any
    /// is, its Flush submits and waits (see [`Recorder::app_flush`]).
    plain_shared: u32,
    scratch: Vec<u8>,
    /// GPU timestamps (`ts`, VMMATE_GPU_TIMESTAMPS).
    ts: ts::Timestamps,
    /// GR1: the gamma ramp last sent for each window that has one ([`Recorder::set_gamma`]).
    gamma_sent: Vec<(u64, Box<[u16; vmmate_gpucmd::cmd::gamma::ENTRIES]>)>,
    /// HDR1: the output state last sent for each window that is not SDR ([`Recorder::set_hdr`]).
    hdr_sent: Vec<(u64, vmmate_gpucmd::hdr::Output)>,

    // pass formation
    in_pass: bool,
    /// Protocol 1.40 (`Ext::PersistPass`): consumer is currently in persistent-pass mode.
    persist_sent: bool,
    /// RTV/DSV view id -> parent resource id (detects aliased bound targets for Finding 9).
    view_resource: crate::fasthash::FastMap<u32, u32>,
    targets: [Target; RTS],
    n_targets: usize,
    depth: Target,
    clear_color: [Option<[f32; 4]>; RTS],
    clear_depth: Option<f32>,
    clear_stencil: Option<u8>,

    // current state (what the app has set): one exchangeable block (SwapDeviceContextState)
    b: Box<Bindings>,
    /// The buffer [`Recorder::set_constant_bytes_with`] fills; it changes places with a slot's
    /// bytes when they differ, so steady-state constant updates allocate nothing (G06).
    cb_scratch: Vec<u8>,
    sent_gs: Option<u32>,
    sent_tess: Option<(u32, u32)>,
    /// The depth bounds of later draws (`set_depth_bounds`; (0, 1): off) and what the open
    /// pass has (the consumer starts each pass at (0, 1)).
    depth_bounds: (f32, f32),
    sent_depth_bounds: (f32, f32),
    /// The bytes each vertex buffer slot may read (`set_vertex_buffer_sizes`, D3D12 views;
    /// `u32::MAX`: the whole buffer) and what the open pass has (every SetVertexBuffers leaves
    /// its slots at `u32::MAX` on the consumer).
    vb_sizes: [u32; VBS],
    sent_vb_sizes: [u32; VBS],
    /// The async compute lane the stream is on (`queue_lane`; 0: the direct lane).
    lane: u8,

    // what the open pass has been sent
    sent_pso: Option<PipelineState>,
    sent_dynamic: Option<DynamicState>,
    sent_vbs: [VertexBuffer; VBS],
    sent_ib: Option<(u32, u32, u32)>,
    sent_cbs: [[Cb; CBS]; STAGES],
    sent_srvs: [[u32; SRVS]; STAGES],
    sent_samplers: [[u32; SAMPLERS]; STAGES],
    viewports_dirty: bool,
    scissors_dirty: bool,
    /// Slots set since the last `sync` (or since the pass began): `sync` looks only there.
    dirty_vbs: Dirty,
    /// Constant-buffer slots per stage to check (bit per slot): bindings, inline contents.
    dirty_cbs: [u16; STAGES],
    /// With `lean_calls`: bumped by every method that can change `draw_push_bytes`' inputs
    /// (`cb_changed`), and the generation and value it last published.
    cb_gen: u64,
    need_memo: (u64, u64),
    dirty_srvs: [Dirty; STAGES],
    dirty_samplers: [Dirty; STAGES],
    dirty_ps_uavs: Dirty,
    /// Compare every slot at every draw (the behaviour before the dirty windows):
    /// `VMMATE_D3D_FULL_SYNC=1`, and the reference side of the equivalence test.
    full_sync: bool,

    sent_ps_uavs: [u32; UAVS],
    /// Commands recorded that may write a buffer the CPU does not see (dispatches, UAV
    /// clears, CopyStructureCount, draws with pixel UAVs or stream-output targets bound):
    /// Map of a default buffer reads back only when this moved since its last readback.
    uav_writes: u64,

    // inline constant buffers (executor phase 3): small DEFAULT or DYNAMIC constant
    // buffers (UpdateSubresource, Map/Unmap) live here, on the producer side; a draw sends the
    // bound range as `SetConstantBytes` when it changed (no executor-side rename). Any
    // other use of such a buffer (copies, readback, compute) first writes its contents
    // to the executor's buffer and turns this off for it (`materialize`).
    inline_cbs: crate::fasthash::FastMap<u32, InlineCb>,
    /// Zero-copy dynamic constant-buffer slab ring (`VMMATE_D3D_DYNCB_RING`, declared after
    /// `tx` so slabs drop only after `tx` detaches and drains the executor).
    dyncb: dyncb::DynCbRing,
    /// Explicitly disables `dyncb` on this recorder (used by providers such as
    /// `vmmate-d3d-ndll` that do not wire `map_dyncb`/`unmap_dyncb`).
    dyncb_disabled: bool,
    inline_on: bool,
    /// Version of the inline buffer each slot's bytes were sent from (with `sent_cbs`).
    sent_inline: [[u64; CBS]; STAGES],
    /// The same for the compute stage's slots (with `sent_cs`; 0: none sent).
    sent_inline_cs: [u64; CBS],
    inline_updates: u64,
    inline_sends: u64,
    materialized: u64,
    update_bytes: u64,
    heap_full_waits: u64,
    /// What [`with_heap_room`] already did for the create running under the lock now (its
    /// fallback after the unlocked heap wait): [`HeapPrior::Nothing`] everywhere else.
    heap_prior: HeapPrior,
    buffer_readbacks: u64,
    /// Why the next submission is made (a `bstats::col::SUBMIT_*` column, SC1): set right
    /// before it, back to `SUBMIT_OTHER` once it is made.
    submit_cause: usize,

    /// The compute state the consumer has (protocol 1.3: it persists across passes there,
    /// so only changes are sent, before a dispatch).
    sent_cs: Compute,

    /// Stream-output targets were bound (ClearState unbinds them).
    so_bound: bool,
    /// Stream output, as the executor places it (`so_account`): the objects' output
    /// shapes, the targets (id, bytes), the targets' filled sizes (None: only the GPU
    /// knows) and the running statistics (SO_STATISTICS queries: primitives written,
    /// storage needed).
    so_infos: crate::fasthash::FastMap<u32, SoInfo>,
    so_targets: [(u32, u64); 4],
    so_filled: crate::fasthash::FastMap<u32, Option<u64>>,
    /// Buffers whose virtual address range the executor holds (`Ext::BufferVa`): its registry
    /// mirrored (registered, unregistered with length 0, or gone with Destroy), so a
    /// registration past `vmmate_gpucmd::roots::MAX_ENTRIES` is refused here, never there.
    root_vas: std::collections::HashSet<u32>,
    pub so_written: u64,
    pub so_needed: u64,
    /// Stream-output statistics the GPU counted (every stream-output draw, protocol 1.8):
    /// (written, needed) so far, and the executor's last (wrapping) words.
    so_gpu: (u64, u64),
    so_gpu_words: (u32, u32),
    /// Pipeline statistics (`VMMATE_D3D11_QUERIES=1`, [`crate::pipestats`]): the totals so
    /// far (None until the first PIPELINE_STATISTICS query begins: no cost before), and the
    /// geometry and compute shapes of the shaders created while the switch is on (parsed
    /// outside the lock by the COM layer, [`Recorder::note_shape`]).
    pipe_stats: Option<Box<crate::pipestats::PipeStats>>,
    stage_shapes: Option<crate::fasthash::FastMap<u32, crate::pipestats::StageShape>>,
    /// PIPELINE_STATISTICS queries between Begin and End on this recorder
    /// ([`Recorder::stats_queries_open`]).
    stats_open: u32,
    /// The last fence submitted, readable without this recorder's lock (event-query polls,
    /// [`Recorder::submitted_cell`]).
    submitted: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// A stream-output draw the GPU counted since its statistics were last read.
    so_gpu_dirty: bool,
    skipped_draws: u64,
    /// DispatchMesh commands sent: [amplification, x, y, z, buffer, offset] (tests).
    #[cfg(test)]
    pub test_mesh: Vec<[u32; 6]>,

    /// A8_UNORM render targets stored as R8 (`format::a8_as_r8`, [`a8_blend`]): the
    /// blend descriptions by state id (kept only with the switch on), the ids whose D3D11.1
    /// description enables a logic op, and the states derived per (app state, A8 target
    /// mask): Some(id) sent instead, None refuses the draw.
    blend_descs: crate::fasthash::FastMap<u32, vmmate_gpucmd::cmd::BlendDesc>,
    logic_op_blends: crate::fasthash::FastMap<u32, ()>,
    a8_blends: crate::fasthash::FastMap<(u32, u8), Option<u32>>,
    /// Refusal classes already logged (bit 0 logic op, bit 1 dual source).
    a8_logged: u8,
    /// `format::a8_as_r8`, set by [`Recorder::set_a8_r8`] (this file is shared with test
    /// crates that lack the format module).
    a8_r8: bool,
    /// Draws refused for a blend state no A8-as-R8 target can take.
    pub a8_refused_draws: u64,
    /// Occlusion query cells (None until the first counted query), and
    /// queries that found no free cell (they read "visible").
    occl: Option<OcclCells>,
    pub occl_alloc_misses: u64,
    /// [`occlusion_switch`] at creation, and the consumer minor that counts
    /// (`MINOR_OCCLUSION`; tests set their own).
    occl_on: bool,
    occl_minor: u16,
    /// Indirect draws recorded for the GPU to read (`Recorder::draw_indirect`).
    indirect_gpu: u64,
    /// Indirect draws read back instead, per `IndirectFallback` cause.
    indirect_fallbacks: [u64; IndirectFallback::COUNT],
    /// D3D12 ExecuteIndirect's call header (protocol 1.34) waiting for the call's first gated
    /// command that reaches the ring ([`Recorder::begin_indirect_call`]), and whether it went out.
    call: Option<PendingCall>,
    call_sent: bool,
    /// Blend states derived for A8-as-R8 targets (the device's exposure summary).
    pub a8_derived_blends: u64,
    pub a8_exposure: A8Exposure,
    /// The summary went out ([`Recorder::take_a8_summary`]: device release or process detach).
    a8_summary_taken: bool,
    /// Render target views of A8_UNORM buffers (D3D11_RTV_DIMENSION_BUFFER): the buffer keeps
    /// A8 (only textures are stored as R8), so their targets take no A8-as-R8 remap.
    pub(crate) a8_buffer_rtvs: crate::fasthash::FastMap<u32, ()>,
    /// UAVs of A8_UNORM textures stored as R8 (view → texture id and shape), for the
    /// `a8-r8 dispatch` lines ([`Recorder::note_a8_uav`]).
    a8_uavs: crate::fasthash::FastMap<u32, (u32, A8Texture)>,
    /// Bit n: compute UAV slot n holds one of `a8_uavs` (all a dispatch tests; 0 on a device
    /// without A8 UAVs).
    cs_a8_uavs: u32,
    /// Compute shaders' [`dump_hash`] and bytecode while A8-as-R8 is on, read only to format
    /// an `a8-r8 dispatch` line.
    a8_cs: crate::fasthash::FastMap<u32, (u64, std::sync::Arc<[u8]>)>,
    /// (shader hash, texture id) pairs logged, the lines so far, and the lines the caller has
    /// yet to log ([`Recorder::take_a8_lines`]).
    a8_dispatch_seen: crate::fasthash::FastSet<(u64, u32)>,
    a8_dispatch_lines: u64,
    a8_lines: Vec<String>,

    /// Producer memory the consumer may still read (`BufferMemory` regions of destroyed
    /// buffers), freed once the fence stored with it completed.
    retired: Vec<(u64, Mapping)>,
    /// Bytes in `retired`.
    retired_bytes: usize,
    /// Bytes retired behind the fence not submitted yet (since the last submission): what
    /// the retire budget compares.
    unsubmitted_bytes: usize,
    /// `VMMATE_D3D11_RETIRE2=1` (`crate::retire2`): retired memory past the budget submits
    /// its fence, and completed waits free retired memory.
    retire2: bool,
    /// `VMMATE_D3D11_READBACK2=1` (`crate::readback2`): a readback issued ahead is submitted
    /// before the next draw or dispatch, so a Map waits for the work up to its copy only.
    readback2: bool,
    /// The fence of the last readback issued ahead while `readback2` is on (0: none since the
    /// last early submission or Present); submitted early if it is still above `fence`.
    readback_due: u64,
    /// Early submissions this frame (since the last Present), and in all (statistics).
    readback_flushes_frame: u32,
    readback_flushes: u64,
    /// F3 (`VMMATE_D3D_UNLOCKED_WAIT=1`, set by the face): the executor's fence wait for
    /// threads holding no lock; None: every wait runs under the caller's lock, as on main.
    unlocked: Option<SharedWait>,
    /// BET-STALL (`VMMATE_D3D12_APP_LATENCY=1`, set by the face): the executor's fence wait for
    /// a Present's frame-latency ticket the app's thread waits on ([`Recorder::present_ticket`]).
    app_wait: Option<SharedWait>,
    /// A face's lock scope is open ([`Recorder::begin_unlocked`]): waits that only gate the
    /// caller's return ([`Recorder::wait_completed_after`]) are left to the scope's end.
    unlocked_scope: bool,
    /// The latest wait the open scope left for its end: (fence, boundary column).
    deferred: Option<(u64, usize)>,
    /// Submissions made for the retire budget, and waits for its cap (statistics).
    retire_flushes: u64,
    retire_cap_waits: u64,
    /// The completed fence when the last cap wait failed (timed out or broken): no cap wait
    /// until a fence completes past it (`retire2::retire_cap_wait_due`).
    retire_cap_stalled: Option<u64>,
    /// Fences of the Presents still in flight (asynchronous executor only).
    presents: VecDeque<u64>,
    frames_in_flight: u32,
    /// The last Present's frame-latency wait (ns; timed only when it waits and
    /// [`Self::time_present_waits`] turned timing on): what [`Self::take_present_wait_ns`]
    /// hands to the swap chain (PC1, `crate::pwait`).
    present_wait_ns: u64,
    time_present_waits: bool,
    /// The object id counter shared with chunk recorders ([`Recorder::share_ids`]); None:
    /// `next_id` alone.
    ids: Option<std::sync::Arc<std::sync::atomic::AtomicU32>>,
    /// Chunk mode's bookkeeping ([`chunk`]); None: the device recorder.
    chunk: Option<Box<chunk::Mode>>,
    /// The record budget all D3D11 deferred contexts' chunks of this device share
    /// ([`Recorder::chunk_cfg11`]; made on first use).
    budget11: Option<std::sync::Arc<chunk::Budget>>,
    /// D3D12 stream-output targets are bound on the consumer (`so_targets12`; it keeps them
    /// across passes): a splice unbinds them first, as each serial list's start does.
    so12_bound: bool,
    /// Draws and indirect dispatches recorded, with their arguments (tests: what an indirect
    /// call recorded, whatever else a readback of its arguments pushed).
    #[cfg(test)]
    pub test_draws: Vec<TestDraw>,
    /// Clears, uploads and discards asked of the recorder (tests of ClearView and the
    /// deferred contexts' discards, with or without an executor), at most 4096.
    #[cfg(test)]
    pub test_ops: Vec<TestOp>,
}

/// A clear, upload or discard asked of the recorder ([`Recorder::test_ops`]).
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub enum TestOp {
    ClearRtv(u32, [f32; 4]),
    ClearDsv(u32, u32),
    ClearUav(u32, bool, [u32; 4]),
    /// Texture, subresource, box, the first (up to 16) bytes of the upload.
    Update(u32, u32, Option<Box3>, Vec<u8>),
    /// Buffer, byte offset, the first (up to 16) bytes.
    UpdateBuffer(u32, u32, Vec<u8>),
    Discard(u32),
    /// [`Recorder::order_after_clears`].
    Ordered,
}

/// Why an indirect draw's arguments are still read back with `VMMATE_D3D11_GPU_INDIRECT` on
/// ([`Recorder::draw_indirect`]): the consumer is older than protocol 1.24, or stream output
/// needs the counts on this side (`so_account`). Everything else the executor can route
/// (geometry shaders, tessellation, unaligned index offsets, odd strides) goes to the GPU
/// command, and the executor reads those counts itself where it must, without stalling the
/// app thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndirectFallback {
    /// The executor does not run `Ext::DrawIndirect`.
    Consumer,
    /// A stream-output object (with or without a geometry shader): the recorder accounts
    /// the vertices written (`so_account`).
    StreamOutput,
}

impl IndirectFallback {
    pub const COUNT: usize = 2;
    pub const ALL: [IndirectFallback; Self::COUNT] =
        [IndirectFallback::Consumer, IndirectFallback::StreamOutput];

    pub fn name(self) -> &'static str {
        match self {
            IndirectFallback::Consumer => "executor older than protocol 1.24",
            IndirectFallback::StreamOutput => "stream output",
        }
    }
}

/// What became of an indirect draw whose argument readback failed
/// ([`Recorder::indirect_readback_failed`]): never a silent drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndirectReadbackFailure {
    /// A chunk recorder (D3D11 deferred list, `VMMATE_D3D11_DEFERRED_PAR`) cannot wait: the
    /// chunk spoiled, so the list replays its calls serially on the immediate context.
    Chunk,
    /// The readback did not complete (fence timeout, upload heap full): the draw was recorded
    /// for the GPU to read its arguments (protocol 1.24) instead.
    Rescued,
    /// The command stream is broken: nothing is drawn any more.
    Broken,
    /// The readback did not complete and the GPU cannot read the arguments for this cause:
    /// the draw is dropped.
    Lost(IndirectFallback),
    /// The readback did not complete and the rescue is switched off
    /// (`VMMATE_D3D11_INDIRECT_RESCUE=0`): the draw is dropped.
    RescueOff,
}

/// A recorded draw or indirect dispatch ([`Recorder::test_draws`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestDraw {
    Draw(u32, u32, u32, u32),
    Indexed(u32, u32, u32, i32, u32),
    DispatchIndirect(u32, u32),
    /// An indirect draw the GPU reads (buffer, offset, indexed).
    DrawIndirect(u32, u32, bool),
    /// The count gate of the indirect command that follows ([`CountGate`]).
    Gate(u32, u32, u32),
    /// A D3D12 ExecuteIndirect call header of `n` records, and its end.
    Call(u32),
    CallEnd,
}

/// A D3D12 ExecuteIndirect call header (`Ext::IndirectCall`) not sent yet.
struct PendingCall {
    args: u32,
    first: u32,
    stride: u32,
    n: u32,
    at: u32,
    ops: Vec<u32>,
}

/// D3D12 ExecuteIndirect's gate on the GPU (protocol 1.33, `Ext::IndirectCount`): the indirect
/// draw or dispatch it is sent with runs only when the u32 at byte `offset` of `buffer` (when
/// there is one) is greater than `index` (the command's position in its call), and its work
/// is within `work`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountGate {
    /// The count buffer (0: none, the gate only caps the work).
    pub buffer: u32,
    pub offset: u32,
    pub index: u32,
    /// The command's work cap (0: none): vertices or indices times instances, or groups.
    pub work: u32,
}

/// What the app has set on the immediate context, as one block the recorder owns through a
/// pointer: SwapDeviceContextState exchanges it with a state object's ([`SavedState`]) instead
/// of copying it slot by slot. 128-byte aligned (Apple cores' cache line), with the fields
/// every draw compares in full (pipeline and dynamic state, shaders, index buffer) first, in
/// its first lines; the slot tables follow, compared only inside their dirty windows.
#[repr(C, align(128))]
struct Bindings {
    pso: PipelineState,
    dynamic: DynamicState,
    /// The geometry shader (Ext::SetGeometryShader, protocol 1.6; pass state).
    gs: u32,
    /// The hull and domain shaders (Ext::SetTessShaders, protocol 1.20; pass state).
    tess: (u32, u32),
    ib: (u32, u32, u32),
    /// Bit per shader stage the executor cannot run yet (geometry 1, hull 2, domain 4)
    /// that has a shader bound: draws are skipped while any is set (a draw without its
    /// geometry/tessellation stage would rasterize the wrong primitives).
    unexecuted: u8,
    /// Some pixel-shader UAV slot is bound (draws may write buffers through it).
    ps_uav_any: bool,
    vbs: [VertexBuffer; VBS],
    cbs: [[Cb; CBS]; STAGES],
    srvs: [[u32; SRVS]; STAGES],
    samplers: [[u32; SAMPLERS]; STAGES],
    /// Pixel-shader UAVs (pass state, sent like other draw bindings).
    ps_uavs: [u32; UAVS],
    /// The compute stage's bindings (sent before a dispatch, against `sent_cs`).
    cs: Compute,
    viewports: Vec<Viewport>,
    scissors: Vec<Rect>,
    /// Inline constant buffers (`SetConstantBytes`, Metal set*Bytes; Direct3D 9's
    /// constant registers): pass state, (re)sent when changed or in a new pass.
    cb_bytes: [[Vec<u8>; CBS]; STAGES],
    cb_bytes_dirty: [[bool; CBS]; STAGES],
}

impl Bindings {
    /// ClearState's state: everything unbound, the default pipeline state.
    fn cleared() -> Bindings {
        Bindings {
            pso: default_pso(),
            dynamic: default_dynamic(),
            gs: 0,
            tess: (0, 0),
            ib: (0, 0, 0),
            unexecuted: 0,
            ps_uav_any: false,
            vbs: [VertexBuffer::default(); VBS],
            cbs: [[Cb::default(); CBS]; STAGES],
            srvs: [[0; SRVS]; STAGES],
            samplers: [[0; SAMPLERS]; STAGES],
            ps_uavs: [0; UAVS],
            cs: Compute::EMPTY,
            viewports: Vec::new(),
            scissors: Vec::new(),
            cb_bytes: Default::default(),
            cb_bytes_dirty: [[false; CBS]; STAGES],
        }
    }
}

/// A parked immediate-context state (an inactive ID3DDeviceContextState's): the binding
/// block and the pass-formation and stream-output state that goes with it. Exchanged with
/// the recorder's by [`Recorder::exchange_state`].
pub struct SavedState {
    b: Box<Bindings>,
    targets: [Target; RTS],
    n_targets: usize,
    depth: Target,
    so_targets: [(u32, u64); 4],
    so_bound: bool,
}

impl SavedState {
    /// The cleared state (a state object that was never active).
    pub fn cleared() -> SavedState {
        SavedState {
            b: Box::new(Bindings::cleared()),
            targets: [Target::default(); RTS],
            n_targets: 0,
            depth: Target::default(),
            so_targets: [(0, 0); 4],
            so_bound: false,
        }
    }
}

/// Compute-stage bindings.
#[derive(Clone, Copy, PartialEq)]
struct Compute {
    shader: u32,
    cbs: [Cb; CBS],
    srvs: [u32; SRVS],
    samplers: [u32; SAMPLERS],
    uavs: [u32; UAVS],
}

impl Compute {
    const EMPTY: Compute = Compute {
        shader: 0,
        cbs: [Cb {
            buffer: 0,
            offset: 0,
            size: 0,
        }; CBS],
        srvs: [0; SRVS],
        samplers: [0; SAMPLERS],
        uavs: [0; UAVS],
    };
    /// What a stream's consumer has when it is not known (a chunk's start, after a splice):
    /// matches no real binding, so the next dispatch sends every compute slot.
    const UNKNOWN: Compute = Compute {
        shader: u32::MAX,
        cbs: [Cb {
            buffer: u32::MAX,
            offset: u32::MAX,
            size: u32::MAX,
        }; CBS],
        srvs: [u32::MAX; SRVS],
        samplers: [u32::MAX; SAMPLERS],
        uavs: [u32::MAX; UAVS],
    };
}

thread_local! {
    /// (heap id, offset, reserved bytes) for this thread's next CreateBuffer/CreateTexture*:
    /// set by [`place_next`] right before the D3D11 call that creates a D3D12 placed resource.
    static NEXT_PLACE: std::cell::Cell<Option<(u32, u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Places the resource this thread's next D3D11 CreateBuffer/CreateTexture* makes at
/// `offset` of heap `heap` (protocol 1.12 `Place`, `size` bytes reserved there). Returns a
/// guard that drops an unused placement (a creation that failed before recording).
pub fn place_next(heap: u32, offset: u64, size: u64) -> PlaceGuard {
    NEXT_PLACE.set(Some((heap, offset, size)));
    PlaceGuard
}

/// See [`place_next`].
pub struct PlaceGuard;

impl Drop for PlaceGuard {
    fn drop(&mut self) {
        NEXT_PLACE.set(None);
    }
}

thread_local! {
    /// (D3D12 tile width, height, first packed mip) for this thread's next CreateTexture2D:
    /// set by [`reserve_next`] right before the D3D11 call that creates a D3D12 reserved texture.
    static NEXT_RESERVE: std::cell::Cell<Option<(u32, u32, u32)>> = const { std::cell::Cell::new(None) };
}

/// Makes the texture this thread's next D3D11 CreateTexture2D creates a reserved texture
/// (`Ext::ReserveTexture`, docs/designs/d3d12-tiled.md): D3D12 tiles of `tile` texels, mips
/// from `packed_mip` on packed. Returns a guard that drops an unused reservation.
pub fn reserve_next(tile: (u32, u32), packed_mip: u32) -> ReserveGuard {
    NEXT_RESERVE.set(Some((tile.0, tile.1, packed_mip)));
    ReserveGuard
}

/// See [`reserve_next`].
pub struct ReserveGuard;

impl Drop for ReserveGuard {
    fn drop(&mut self) {
        NEXT_RESERVE.set(None);
    }
}

impl Recorder {
    /// Initializes a ring in `ring` (must be [`ring::ring_bytes`] of a valid capacity)
    /// and attaches the producer. `heap` is the upload heap. The kick hook starts as a
    /// no-op; set one with [`Recorder::set_kick`].
    pub fn new(ring: Mapping, heap: Mapping) -> Result<Recorder, RingError> {
        // SAFETY: `ring` is valid for `len` bytes and owned by the recorder for its whole
        // life (dropped after the producer); no one else is attached yet.
        unsafe {
            ring::init(ring.as_ptr(), ring.len())?;
            Recorder::adopt(ring, heap)
        }
    }

    /// Attaches the producer to a ring that [`ring::init`] already initialized, which an
    /// executor may have attached to since (the WoW64 native front adopts the ring the
    /// i686 side initialized and attached on a Wine thread, so the consumer's header words stay).
    ///
    /// # Safety
    /// `ring` holds an initialized ring no other producer is attached to, valid for its length
    /// for the recorder's whole life.
    pub unsafe fn adopt(ring: Mapping, heap: Mapping) -> Result<Recorder, RingError> {
        // SAFETY: the caller's contract.
        let prod = unsafe { Producer::attach(ring.as_ptr(), ring.len())? };
        let heap_len = heap.len() as u64;
        Ok(Recorder {
            tx: Tx {
                kick: Box::new(|| {}),
                asynk: None,
                present_hwnd: 0,
                prod,
                broken: false,
                gone: false,
                commands: 0,
                kicks: 0,
                kicked_commands: 0,
                committed_commands: 0,
                wait_cause: crate::bstats::col::FW_OTHER_NS,
                chunk: None,
                backpressure: false,
                space_wait: false,
                ss: SpaceStats::default(),
                wait_word: wait_word(),
                reserve: None,
                #[cfg(test)]
                space_probe: Default::default(),
                backpressure_max: BACKPRESSURE_MAX,
                fallback_streak: 0,
                ks: KickStats::default(),
            },
            ring,
            heap_mem: heap,
            // the heap's last HEAP_ALIGN bytes are the permanent clock-answer slot (ts.rs), never
            // allocated: an answer polled late is never overwritten by later uploads
            heap: UploadHeap::new(heap_len.saturating_sub(HEAP_ALIGN), HEAP_ALIGN),
            next_id: 0,
            fence: 0,
            fenced_commands: 0,
            plain_shared: 0,
            scratch: Vec::new(),
            ts: ts::Timestamps::default(),
            gamma_sent: Vec::new(),
            hdr_sent: Vec::new(),
            in_pass: false,
            persist_sent: false,
            view_resource: crate::fasthash::FastMap::default(),
            b: Box::new(Bindings::cleared()),
            cb_scratch: Vec::new(),
            targets: [Target::default(); RTS],
            n_targets: 0,
            depth: Target::default(),
            clear_color: [None; RTS],
            clear_depth: None,
            clear_stencil: None,
            sent_gs: Some(0),
            sent_tess: Some((0, 0)),
            depth_bounds: (0.0, 1.0),
            sent_depth_bounds: (0.0, 1.0),
            vb_sizes: [u32::MAX; VBS],
            sent_vb_sizes: [u32::MAX; VBS],
            lane: 0,
            sent_pso: None,
            sent_dynamic: None,
            sent_vbs: [VertexBuffer::default(); VBS],
            sent_ib: None,
            sent_cbs: [[Cb::default(); CBS]; STAGES],
            inline_cbs: crate::fasthash::FastMap::default(),
            dyncb: dyncb::DynCbRing::default(),
            dyncb_disabled: false,
            holds: Holds::default(),
            inline_on: vmmate_brand::var("VMMATE_D3D_INLINE_CB").map_or(true, |v| v != "0"),
            sent_inline: [[0; CBS]; STAGES],
            sent_inline_cs: [0; CBS],
            inline_updates: 0,
            inline_sends: 0,
            materialized: 0,
            update_bytes: 0,
            heap_full_waits: 0,
            heap_prior: HeapPrior::Nothing,
            buffer_readbacks: 0,
            submit_cause: crate::bstats::col::SUBMIT_OTHER,
            sent_srvs: [[0; SRVS]; STAGES],
            sent_samplers: [[0; SAMPLERS]; STAGES],
            viewports_dirty: false,
            scissors_dirty: false,
            dirty_vbs: Dirty::NONE,
            dirty_cbs: [0; STAGES],
            cb_gen: 1,
            need_memo: (0, 0),
            dirty_srvs: [Dirty::NONE; STAGES],
            dirty_samplers: [Dirty::NONE; STAGES],
            dirty_ps_uavs: Dirty::NONE,
            full_sync: vmmate_brand::var("VMMATE_D3D_FULL_SYNC").is_ok_and(|v| v == "1"),
            sent_ps_uavs: [0; UAVS],
            uav_writes: 0,
            sent_cs: Compute::EMPTY,
            so_bound: false,
            so_infos: Default::default(),
            so_targets: [(0, 0); 4],
            so_filled: Default::default(),
            root_vas: Default::default(),
            so_written: 0,
            so_needed: 0,
            so_gpu: (0, 0),
            so_gpu_words: (0, 0),
            pipe_stats: None,
            stage_shapes: crate::pipestats::switch().then(Default::default),
            stats_open: 0,
            submitted: Default::default(),
            so_gpu_dirty: false,
            skipped_draws: 0,
            #[cfg(test)]
            test_mesh: Vec::new(),
            blend_descs: Default::default(),
            logic_op_blends: Default::default(),
            a8_blends: Default::default(),
            a8_logged: 0,
            a8_r8: false,
            a8_refused_draws: 0,
            occl: None,
            occl_alloc_misses: 0,
            occl_on: occlusion_switch(),
            occl_minor: vmmate_gpucmd::MINOR_OCCLUSION,
            indirect_gpu: 0,
            indirect_fallbacks: [0; IndirectFallback::COUNT],
            call: None,
            call_sent: false,
            a8_derived_blends: 0,
            a8_exposure: A8Exposure::default(),
            a8_summary_taken: false,
            a8_buffer_rtvs: Default::default(),
            a8_uavs: Default::default(),
            cs_a8_uavs: 0,
            a8_cs: Default::default(),
            a8_dispatch_seen: Default::default(),
            a8_dispatch_lines: 0,
            a8_lines: Vec::new(),
            retired: Vec::new(),
            retired_bytes: 0,
            unsubmitted_bytes: 0,
            retire2: crate::retire2::on(),
            readback2: crate::readback2::on(),
            readback_due: 0,
            readback_flushes_frame: 0,
            readback_flushes: 0,
            unlocked: None,
            app_wait: None,
            unlocked_scope: false,
            deferred: None,
            retire_flushes: 0,
            retire_cap_waits: 0,
            retire_cap_stalled: None,
            presents: VecDeque::new(),
            frames_in_flight: DEFAULT_FRAMES_IN_FLIGHT,
            present_wait_ns: 0,
            time_present_waits: false,
            ids: None,
            chunk: None,
            budget11: None,
            so12_bound: false,
            #[cfg(test)]
            test_draws: Vec::new(),
            #[cfg(test)]
            test_ops: Vec::new(),
        })
    }

    /// A recorder over freshly allocated host memory (default sizes).
    pub fn new_host() -> Option<Recorder> {
        let ring = Mapping::host(ring::ring_bytes(RING_CAPACITY))?;
        let heap = Mapping::host(HEAP_SIZE)?;
        Recorder::new(ring, heap).ok()
    }

    /// See the `retire2` field (tests pick either arm).
    #[cfg(test)]
    pub(crate) fn set_retire2(&mut self, on: bool) {
        self.retire2 = on;
    }

    /// See the `readback2` field (tests pick either arm).
    #[cfg(test)]
    pub(crate) fn set_readback2(&mut self, on: bool) {
        self.readback2 = on;
    }

    /// See the `full_sync` field (tests).
    #[cfg(test)]
    pub(crate) fn set_full_sync(&mut self, on: bool) {
        self.full_sync = on;
    }

    /// `VMMATE_GPU_OCCLUSION` for this recorder, counting from consumer minor `minor` on
    /// (tests pick the minor a fake consumer advertises).
    #[cfg(test)]
    pub(crate) fn set_occlusion(&mut self, on: bool, minor: u16) {
        self.occl_on = on;
        self.occl_minor = minor;
    }

    pub fn set_kick(&mut self, kick: Kick) {
        if self.persist_sent {
            self.persist_sent = false;
            self.reset_sent_shadows();
        }
        self.tx.kick = kick;
    }

    /// Runs on an asynchronous executor: submissions only wake it (the [`Kick`] stays the
    /// synchronous fallback for a full ring), fence waits block in `a.wait`, and Presents
    /// keep at most [`Recorder::set_frames_in_flight`] frames ahead of the GPU.
    pub fn set_async(&mut self, a: Async) {
        if self.persist_sent {
            self.persist_sent = false;
            self.reset_sent_shadows();
        }
        self.tx.asynk = Some(a);
    }

    /// `VMMATE_GPU_KICK_ASYNC=1` (KA1): with an asynchronous executor, a full ring waits only
    /// for space instead of a synchronous kick's whole drain (no effect without one).
    pub fn set_kick_async(&mut self, on: bool) {
        self.tx.backpressure = on;
    }

    /// `VMMATE_RING_SPACE_WAIT=1`: with an asynchronous executor, a full ring waits for space on
    /// any ring size and falls back to synchronous kicks only on an executor error or a GPU hang
    /// (no effect without one).
    pub fn set_ring_space_wait(&mut self, on: bool) {
        self.tx.space_wait = on;
    }

    /// `VMMATE_RING_SPACE_WAIT=1`'s reserve before the lock and heap-room wait
    /// ([`reserve_ring`], [`with_heap_room`]), with `wait`, the executor's fence wait callable
    /// without the lock. Only after [`Recorder::set_ring_space_wait`]`(true)` with an
    /// asynchronous executor; otherwise nothing changes.
    pub fn set_ring_reserve(&mut self, wait: SharedWait) {
        if !self.tx.space_wait || self.tx.asynk.is_none() || self.is_chunk() {
            return;
        }
        let cap = self.tx.prod.capacity() as u64;
        self.tx.reserve = Some(std::sync::Arc::new(RingReserve {
            tail: Line(std::sync::atomic::AtomicU64::new(self.tx.prod.written())),
            // SAFETY: the reserve's users hold the recorder (and so its ring) while they use it
            // ([`Recorder::ring_reserve`]).
            cell: unsafe { self.tx.prod.space_cell() },
            wait,
            bytes: RESERVE_BYTES.min(cap / 4),
            draw_need: Default::default(),
            waits: Default::default(),
            wait_ns: Default::default(),
            wait_max_ns: Default::default(),
            present_waits: Default::default(),
            present_wait_ns: Default::default(),
            present_wait_max_ns: Default::default(),
            word: self.tx.wait_word,
            #[cfg(test)]
            probe: Default::default(),
        }));
    }

    /// G21 `VMMATE_D3D_WAIT_WORD` ([`wait_word`], read when the recorder is made): with an
    /// asynchronous executor whose consumer wakes the read cursor's sleepers, a full ring and the
    /// reserve before the lock sleep on the read cursor instead of yielding and sleeping 100 us
    /// at a time. Set it before [`Recorder::set_ring_reserve`]. Off: today's polling verbatim.
    pub fn set_wait_word(&mut self, on: bool) {
        self.tx.wait_word = on;
    }

    /// The reserve a face keeps beside its recorder (None: switch off, no asynchronous
    /// executor). Its ring cursors live in this recorder's ring: use it only while holding the
    /// `Arc` this recorder lives in.
    pub fn ring_reserve(&self) -> Option<std::sync::Arc<RingReserve>> {
        self.tx.reserve.clone()
    }

    /// At the end of a recorder scope: the bytes the next draw's state will push
    /// ([`Recorder::draw_push_bytes`]) for the reserve's next unlocked check
    /// ([`RingReserve::draw_need`]). Nothing without a reserve.
    pub fn publish_draw_need(&mut self) {
        let Some(res) = &self.tx.reserve else {
            return;
        };
        if !lean_calls() {
            res.draw_need
                .store(self.draw_push_bytes(), std::sync::atomic::Ordering::Relaxed);
            return;
        }
        // nothing that feeds the sum changed since the last scope: the value stands
        if self.need_memo.0 == self.cb_gen {
            return;
        }
        let n = self.draw_push_bytes();
        res.draw_need.store(n, std::sync::atomic::Ordering::Relaxed);
        self.need_memo = (self.cb_gen, n);
    }

    /// A constant-buffer binding, inline buffer or inline contents may have changed: the next
    /// `publish_draw_need` sums them again.
    #[inline]
    fn cb_changed(&mut self) {
        self.cb_gen = self.cb_gen.wrapping_add(1);
    }

    /// The constant bytes the next draw's `sync` pushes: each changed slot's inline constant
    /// buffer range and inline constants, with a record header each (an upper bound: `sync`
    /// skips the ones it already sent).
    fn draw_push_bytes(&self) -> u64 {
        const HEADER: u64 = 32;
        let mut n = 0u64;
        for s in 0..STAGES {
            let mut mask = self.dirty_cbs[s];
            while mask != 0 {
                let slot = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let cb = self.b.cbs[s][slot];
                if let Some(c) = (cb.buffer != 0)
                    .then(|| self.inline_cbs.get(&cb.buffer))
                    .flatten()
                {
                    let len = c.bytes.len();
                    let from = (cb.offset as usize).min(len);
                    let to = match cb.size {
                        0 => len,
                        k => (from + k as usize).min(len),
                    };
                    n += HEADER + (to - from).max(16) as u64;
                }
            }
            for slot in 0..CBS {
                if self.b.cb_bytes_dirty[s][slot] {
                    n += HEADER + self.b.cb_bytes[s][slot].len() as u64;
                }
            }
        }
        n
    }

    /// [`reserve_ring`]'s step under the lock, taken only when the producer pushed records it
    /// has not published: publishes them and wakes the executor, then names the read position at
    /// which `need` bytes are free. None when the ring has room after all, or the wait is ruled
    /// out (no reserve, a broken stream, the executor gone).
    pub fn reserve_target(&mut self, need: u64) -> Option<u64> {
        let res = self.tx.reserve.clone()?;
        if self.tx.broken || self.tx.gone {
            return None;
        }
        self.tx.commit_kick();
        let target = (self.tx.prod.written() + need).checked_sub(res.cell.capacity())?;
        (res.cell.read() < target).then_some(target)
    }

    /// [`with_heap_room`]'s check under the lock, before the create changes anything: None
    /// when `need` heap bytes are free (or the switch is off, or the wait cannot leave the
    /// lock: no reserve, a chunk, a broken stream); else a ticket for the oldest heap fence to
    /// wait on unlocked. The first check of a create does what the heap's first full attempt
    /// does ([`Recorder::heap_alloc`]): counts the wait, ends the pass and submits a fence, so
    /// what the heap holds is fenced and the executor has it. Heap ranges are freed only by
    /// [`UploadHeap::retire`] up to the completed fence, so a range is reused only after the
    /// fence after its last use completed, whichever thread allocates it next.
    pub fn heap_ticket(&mut self, need: u64, first: bool) -> Option<FenceTicket> {
        let res = self.tx.reserve.clone()?;
        // a hung GPU: no unlocked wait first, so the create's worst case stays the locked
        // wait's 10 s, as before
        if need == 0 || self.is_chunk() || self.tx.broken || self.tx.gone || self.tx.prod.gpu_hung()
        {
            return None;
        }
        let wait = res.wait.clone();
        let need = need.min(HEAP_CHUNK.min(self.heap.cap()));
        self.heap.retire(self.tx.prod.completed_fence());
        if self.heap.fits(need) {
            return None;
        }
        if first {
            self.heap_full_waits += 1;
            self.split_pass();
            self.submit_fence_for(crate::bstats::col::SUBMIT_HEAP);
            self.heap.retire(self.tx.prod.completed_fence());
            if self.heap.fits(need) {
                return None;
            }
        }
        Some(FenceTicket {
            value: self.heap.oldest_fence()?,
            // SAFETY: the ticket's contract keeps this recorder (and its ring) alive.
            cell: unsafe { self.completed_cell() },
            wait,
            cause: crate::bstats::col::FW_HEAP_NS,
            reserve: Some(res),
        })
    }

    /// The kick counters so far ([`KickStats`]).
    pub fn kick_stats(&self) -> KickStats {
        self.tx.ks
    }

    /// The space-wait counters so far ([`SpaceStats`]).
    pub fn space_stats(&self) -> SpaceStats {
        self.tx.space_stats()
    }

    /// The `kickstats:` line as the device's release prints it.
    pub fn kick_line(&self) -> String {
        self.tx.kick_line()
    }

    /// Whether submissions are asynchronous.
    pub fn is_async(&self) -> bool {
        self.tx.asynk.is_some()
    }

    /// F3 (`VMMATE_D3D_UNLOCKED_WAIT=1`): the executor's fence wait, callable without this
    /// recorder's lock. With it (and an asynchronous executor), waits that only gate the
    /// caller's return run after the face released the lock ([`Recorder::begin_unlocked`]),
    /// and Map(READ) can read back through [`Recorder::readback_ticket`].
    pub fn set_unlocked_wait(&mut self, wait: Option<SharedWait>) {
        self.unlocked = wait;
    }

    /// BET-STALL: the fence wait [`Recorder::present_ticket`] hands out (None: no tickets).
    pub fn set_app_wait(&mut self, wait: Option<SharedWait>) {
        self.app_wait = wait;
    }

    /// BET-STALL S9 (`VMMATE_D3D12_APP_LATENCY=1`): a ticket for the frame of the Present recorded
    /// last (its fence, submitted), for the app's thread to wait on in a later Present instead of
    /// this recorder's own frame-latency wait. None without the wait hook or an asynchronous
    /// executor, on a chunk recorder or a broken stream, or when no Present is in flight.
    pub fn present_ticket(&mut self) -> Option<FenceTicket> {
        let wait = self.app_wait.clone()?;
        if self.tx.asynk.is_none() || self.is_chunk() || self.tx.broken {
            return None;
        }
        let value = *self.presents.back()?;
        // with VMMATE_RING_SPACE_WAIT's reserve, the ticket the recorder's own latency wait would
        // use: it ends on an executor error or a hung GPU and counts the reserve's present waits
        if let Some(t) = self.reserve_ticket(value, crate::bstats::col::FW_PRESENT_NS) {
            return Some(t);
        }
        self.submit_through(value);
        Some(FenceTicket {
            value,
            // SAFETY: the ticket's contract keeps this recorder (and its ring) alive.
            cell: unsafe { self.completed_cell() },
            wait,
            cause: crate::bstats::col::FW_PRESENT_NS,
            reserve: None,
        })
    }

    /// Whether a wait can leave the lock now: an unlocked wait hook, an asynchronous
    /// executor (a synchronous one completes fences only when kicked, under the lock), not a
    /// chunk recorder (its waits spoil it), and a stream that still runs.
    fn unlocked_ok(&self) -> bool {
        self.unlocked.is_some() && self.tx.asynk.is_some() && !self.is_chunk() && !self.tx.broken
    }

    /// `VMMATE_RING_SPACE_WAIT=1`: whether a Present's frame-latency wait can leave the lock
    /// through the reserve (set only with an asynchronous executor and no chunk). A hung GPU
    /// keeps today's locked wait, as a heap ticket does ([`Recorder::heap_ticket`]).
    fn reserve_wait_ok(&self) -> bool {
        self.tx.reserve.is_some() && !self.tx.broken && !self.tx.gone && !self.tx.prod.gpu_hung()
    }

    /// A ticket for fence `value` (submitted first), to wait on after the lock is released;
    /// None when the wait cannot leave the lock (see [`Recorder::set_unlocked_wait`]).
    pub fn fence_ticket(&mut self, value: u64, cause: usize) -> Option<FenceTicket> {
        if !self.unlocked_ok() {
            return None;
        }
        self.submit_through(value);
        Some(FenceTicket {
            value,
            // SAFETY: the ticket's contract keeps this recorder (and its ring) alive.
            cell: unsafe { self.completed_cell() },
            wait: self.unlocked.clone()?,
            cause,
            reserve: None,
        })
    }

    /// `VMMATE_RING_SPACE_WAIT=1`: [`Recorder::fence_ticket`] through the reserve's wait, for
    /// the scope's deferred wait (a Present's frame latency). The ticket ends as a heap
    /// ticket does: 10 s, an executor error, a hung GPU or the executor gone, and nothing waits
    /// again under the lock after it (the frame is already off the Present queue). None
    /// without a reserve, on a broken stream, a gone executor or a hung GPU.
    fn reserve_ticket(&mut self, value: u64, cause: usize) -> Option<FenceTicket> {
        if !self.reserve_wait_ok() {
            return None;
        }
        let res = self.tx.reserve.clone()?;
        self.submit_through(value);
        Some(FenceTicket {
            value,
            // SAFETY: the ticket's contract keeps this recorder (and its ring) alive.
            cell: unsafe { self.completed_cell() },
            wait: res.wait.clone(),
            cause,
            reserve: Some(res),
        })
    }

    /// Opens a face's lock scope: until [`Recorder::end_unlocked`], waits made through
    /// [`Recorder::wait_completed_after`] are left to the scope's end.
    pub fn begin_unlocked(&mut self) {
        self.unlocked_scope = true;
    }

    /// Closes the scope: the ticket of its latest deferred wait (fences complete in order,
    /// so it covers the others), which the face waits on once the lock is released.
    #[must_use = "the deferred wait must run once the lock is released"]
    pub fn end_unlocked(&mut self) -> Option<FenceTicket> {
        self.unlocked_scope = false;
        let (value, cause) = self.deferred.take()?;
        let t = self
            .reserve_ticket(value, cause)
            .or_else(|| self.fence_ticket(value, cause));
        if t.is_none() {
            // the stream broke meanwhile: wait here, as a locked wait would have
            self.wait_fence_for(value, cause);
        }
        t
    }

    /// [`Recorder::wait_completed_for`] for a wait whose caller reads and writes nothing the
    /// GPU uses before it returns and does not need its result (a Present's frame latency):
    /// inside an open scope with unlocked waits (F3, or `VMMATE_RING_SPACE_WAIT=1`'s reserve on
    /// a GPU that has not hung) it only submits, and the face waits after releasing the lock.
    /// True when deferred (the ticket's wait has the result): a wait that
    /// picks memory for the app uses `wait_completed_for`, which returns the real result.
    pub fn wait_completed_after(&mut self, value: u64, cause: usize) -> bool {
        if !self.unlocked_scope || !(self.unlocked_ok() || self.reserve_wait_ok()) {
            return self.wait_completed_for(value, cause);
        }
        self.submit_through(value);
        if self.completed_fence() < value && self.deferred.is_none_or(|(v, _)| v < value) {
            self.deferred = Some((value, cause));
        }
        true
    }

    /// Frames a Present may leave in flight on an asynchronous executor (DXGI's maximum
    /// frame latency, 1..=16): the Present after that many waits until the oldest frame's
    /// GPU work completed.
    pub fn set_frames_in_flight(&mut self, n: u32) {
        self.frames_in_flight = n.clamp(1, 16);
    }

    /// The ring mapping (base, length) for attaching a consumer.
    pub fn ring_memory(&self) -> (*mut u8, usize) {
        (self.ring.as_ptr(), self.ring.len())
    }

    /// The upload heap mapping (base, length).
    pub fn heap_memory(&self) -> (*mut u8, usize) {
        (self.heap_mem.as_ptr(), self.heap_mem.len())
    }

    /// A kick hook that drains the ring in-process and discards the commands (signalling
    /// fences as it sees them): keeps recording alive while no GPU executor is attached.
    /// Readbacks through it return zeros (see the stream contract).
    pub fn drain_kick(&self) -> Option<Kick> {
        let (base, len) = self.ring_memory();
        // SAFETY: the ring outlives the hook (`tx.kick` is dropped before `ring`); this is
        // the ring's only consumer.
        let mut c = unsafe { Consumer::attach(base, len) }.ok()?;
        Some(Box::new(move || {
            let mut fence = None;
            while let Some(r) = c.next_any() {
                match r {
                    Ok(Any::Core(Cmd::Fence { value })) => fence = Some(value),
                    Ok(_) | Err(vmmate_gpucmd::Error::Decode(_)) => {}
                    Err(vmmate_gpucmd::Error::Ring(_)) => break,
                }
            }
            c.release();
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }))
    }

    /// Tests: [`Self::drain_kick`] that also shows each command to `f` with the upload heap's
    /// bytes (where `Data::Heap` payloads are).
    #[cfg(test)]
    pub fn drain_kick_with(
        &self,
        mut f: impl FnMut(&Any<'_>, &[u8]) + Send + 'static,
    ) -> Option<Kick> {
        let (base, len) = self.ring_memory();
        let (heap, heap_len) = self.heap_memory();
        let heap = heap as usize;
        // SAFETY: as in `drain_kick`.
        let mut c = unsafe { Consumer::attach(base, len) }.ok()?;
        Some(Box::new(move || {
            // SAFETY: the heap outlives the hook (`tx.kick` is dropped first); this runs under
            // the recorder's lock, after the producer wrote the payloads it published.
            let heap = unsafe { std::slice::from_raw_parts(heap as *const u8, heap_len) };
            let mut fence = None;
            while let Some(r) = c.next_any() {
                match r {
                    Ok(Any::Core(Cmd::Fence { value })) => fence = Some(value),
                    Ok(a) => f(&a, heap),
                    Err(vmmate_gpucmd::Error::Decode(_)) => {}
                    Err(vmmate_gpucmd::Error::Ring(_)) => break,
                }
            }
            c.release();
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }))
    }

    pub fn stats(&self) -> Stats {
        Stats {
            commands: self.tx.commands,
            kicks: self.tx.kicks,
            fence: self.fence,
            broken: self.tx.broken,
            skipped_draws: self.skipped_draws,
            inline_updates: self.inline_updates,
            inline_sends: self.inline_sends,
            materialized: self.materialized,
            buffer_readbacks: self.buffer_readbacks,
            update_bytes: self.update_bytes,
            heap_full_waits: self.heap_full_waits,
            retired_bytes: self.retired_bytes as u64,
            retired: self.retired.len() as u64,
            retire_flushes: self.retire_flushes,
            retire_cap_waits: self.retire_cap_waits,
        }
    }

    /// The executor's GPU hello (protocol 1.22), None from an older or GPU-less consumer.
    pub fn gpu_hello(&self) -> Option<vmmate_gpucmd::GpuHello> {
        self.tx.prod.gpu_hello()
    }

    /// The display's vblank clock the executor last published (VS1), None from an older
    /// executor or one without a display link.
    pub fn vblank(&self) -> Option<vmmate_gpucmd::vsync::VBlank> {
        self.tx.prod.vblank()
    }

    /// The executor's live words (memory pressure 0 / 1 / 2, bytes allocated on its GPU).
    pub fn gpu_live(&self) -> (u32, u64) {
        self.tx.prod.gpu_live()
    }

    /// Whether the consumer runs geometry shaders (protocol 1.6: mesh draws).
    pub fn executes_geometry(&self) -> bool {
        self.tx.prod.consumer_minor() >= 6
    }

    /// Whether the consumer runs hull and domain shaders (protocol 1.20: DXIL ones).
    pub fn executes_tessellation(&self) -> bool {
        self.tx.prod.consumer_minor() >= 20
    }

    /// Whether the consumer translates DXBC (SM5) hull and domain shaders (protocol 1.21).
    pub fn executes_dxbc_tessellation(&self) -> bool {
        self.tx.prod.consumer_minor() >= 21
    }

    /// Whether the consumer draws D3D12 mesh pipelines (`vmmate_gpucmd::MINOR_MESH`).
    /// Whether the consumer runs async compute lanes (hello bit `ASYNC_COMPUTE`: its
    /// `VMMATE_D3D12_ASYNC_COMPUTE=1`, a second Metal queue and the bounded event wait).
    pub fn runs_lanes(&self) -> bool {
        self.gpu_hello()
            .is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::ASYNC_COMPUTE != 0)
    }

    /// The commands recorded from now on belong to async compute lane `lane` (a lane byte,
    /// `vmmate_gpucmd::asyncq::lane_byte`; docs/designs/d3d12-async-compute.md). Pending clears
    /// go out and the pass ends first: they belong to the lane that recorded them. Nothing for a
    /// consumer without lanes, or when the stream is on that lane already.
    pub fn queue_lane(&mut self, lane: u8) {
        if !self.runs_lanes() || vmmate_gpucmd::asyncq::split_lane_byte(lane).is_none() {
            return;
        }
        let plain = lane & !vmmate_gpucmd::asyncq::LANE_EAGER;
        if plain == self.lane {
            return;
        }
        self.flush_clears();
        self.end_pass();
        self.tx.push(&Ext::QueueLane { lane });
        self.lane = plain;
    }

    /// Lane `lane`'s work so far is its signal point `point` (`Ext::LaneSignal`).
    pub fn lane_signal(&mut self, lane: u8, point: u64) {
        if self.runs_lanes() && point > 0 {
            self.flush_clears();
            self.end_pass();
            self.tx.push(&Ext::LaneSignal { lane, point });
        }
    }

    /// Lane `lane`'s later work waits for lane `on`'s point `point` (`Ext::LaneWait`).
    pub fn lane_wait(&mut self, lane: u8, on: u8, point: u64) {
        if self.runs_lanes() && point > 0 && lane != on {
            self.flush_clears();
            self.end_pass();
            self.tx.push(&Ext::LaneWait { lane, on, point });
        }
    }

    /// Whether the consumer runs D3D12 command lists natively on Metal 4: minor
    /// `MINOR_D3D12_MTL4` and hello bit `D3D12_MTL4`. Every `ListClosed`-family record below goes
    /// out only then; the helpers send nothing (and return false) otherwise.
    pub fn runs_d3d12_mtl4(&self) -> bool {
        self.consumer_minor() >= vmmate_gpucmd::MINOR_D3D12_MTL4
            && self
                .gpu_hello()
                .is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::D3D12_MTL4 != 0)
    }

    /// The native-list executor's hello flags (0 when it runs no native lists): what it runs
    /// beyond the S3 base is `d12native::Caps::of` of them.
    pub fn flags12(&self) -> u32 {
        if !self.runs_d3d12_mtl4() {
            return 0;
        }
        self.gpu_hello().map_or(0, |h| h.flags)
    }

    /// Encode-ahead (docs/designs/d3d12-mtl4.md §5.7): publishes what was pushed (the
    /// `ListClosed` just sent) and wakes an asynchronous executor that advertises early encode,
    /// so it may encode the list before its `Execute12`. A wake only, unlike
    /// [`Recorder::flush_hint`]: the replay's open pass stays open and nothing is submitted (as
    /// a full ring's back-pressure wake), and a synchronous executor is not kicked. False:
    /// nothing was done.
    pub fn wake12(&mut self) -> bool {
        if self.flags12() & vmmate_gpucmd::hello_flags::D3D12_MTL4_EARLY == 0
            || self.tx.asynk.is_none()
        {
            return false;
        }
        self.tx.commit();
        self.tx.wake()
    }

    /// A fresh executor id for a D3D12-native object (list, allocator, root signature, PSO).
    pub fn mint12(&mut self) -> u32 {
        self.alloc_id()
    }

    /// `Ext::ListClosed`: list `list` of allocator `alloc` closed at `generation` with `n_cmds`
    /// Cmd12 records in `ranges`. Changes no pass state, so it may land between a replay's
    /// records. `flags`: `list_flags` (CHECK: the executor only checks it); `word`: where the
    /// executor stores its verdict (0: none); `device`: the device's off word (0: none). False
    /// (nothing sent): the consumer runs no native lists, or too many ranges.
    #[allow(clippy::too_many_arguments, reason = "one argument per record field")]
    pub fn list_closed(
        &mut self,
        list: u32,
        generation: u32,
        alloc: u32,
        n_cmds: u32,
        flags: u32,
        word: u64,
        device: u64,
        ranges: &[vmmate_gpucmd::cmd::ArenaRange],
    ) -> bool {
        if !self.runs_d3d12_mtl4()
            || flags & !vmmate_gpucmd::cmd::list_flags::ALL != 0
            || !word.is_multiple_of(8)
            || !device.is_multiple_of(8)
            || ranges.is_empty()
            || ranges.len() > vmmate_gpucmd::cmd::limits::ARENA_RANGES as usize
            || !ranges.iter().all(vmmate_gpucmd::cmd::arena_range_ok)
        {
            return false;
        }
        self.tx.push(&Ext::ListClosed {
            list,
            generation,
            alloc,
            n_cmds,
            flags,
            word,
            device,
            ranges: vmmate_gpucmd::List::Slice(ranges),
        });
        true
    }

    /// `Ext::Execute12`: the native lists of one run of an ExecuteCommandLists, in order, on a
    /// queue of D3D12_COMMAND_LIST_TYPE `queue`. Pending clears go out and the pass ends first
    /// (the replay's work before the run comes first). False: nothing sent.
    pub fn execute12(&mut self, queue: u32, lists: &[vmmate_gpucmd::cmd::ListRef]) -> bool {
        if !self.runs_d3d12_mtl4() || lists.is_empty() || !matches!(queue, 0 | 2 | 3) {
            return false;
        }
        self.flush_clears();
        self.end_pass();
        for run in lists.chunks(vmmate_gpucmd::cmd::limits::EXECUTE_LISTS as usize) {
            self.tx.push(&Ext::Execute12 {
                queue,
                lists: vmmate_gpucmd::List::Slice(run),
            });
        }
        true
    }

    /// `Ext::AllocReset`: allocator `alloc` reset (or released) at `epoch`; the consumer stores
    /// the epoch at `ack` once nothing reads the allocator's older lists. False: nothing sent.
    pub fn alloc_reset(&mut self, alloc: u32, epoch: u64, ack: u64) -> bool {
        if !self.runs_d3d12_mtl4() || epoch == 0 || !ack.is_multiple_of(8) {
            return false;
        }
        self.tx.push(&Ext::AllocReset { alloc, epoch, ack });
        true
    }

    /// `Ext::RootSig12`: root signature `id`'s packed layout (vmmate-d3d12 `rootpack`).
    /// False: nothing sent (no native lists, or beyond the wire limits).
    pub fn root_sig12(
        &mut self,
        id: u32,
        flags: u32,
        size: u32,
        params: &[vmmate_gpucmd::cmd::RootParam12],
        ranges: &[vmmate_gpucmd::cmd::RootRange12],
        samplers: &[vmmate_gpucmd::cmd::StaticSampler12],
    ) -> bool {
        use vmmate_gpucmd::cmd::limits;
        if !self.runs_d3d12_mtl4()
            || params.len() > limits::ROOT_PARAMS as usize
            || ranges.len() > limits::ROOT_RANGES as usize
            || samplers.len() > limits::STATIC_SAMPLERS as usize
            || !vmmate_gpucmd::cmd::root_sig12_ok(
                size,
                ranges.len() as u32,
                params.iter().copied(),
                ranges.iter().copied(),
                samplers.iter().copied(),
            )
        {
            return false;
        }
        self.tx.push(&Ext::RootSig12 {
            id,
            flags,
            size,
            params: vmmate_gpucmd::List::Slice(params),
            ranges: vmmate_gpucmd::List::Slice(ranges),
            samplers: vmmate_gpucmd::List::Slice(samplers),
        });
        true
    }

    /// `Ext::Pso12`: pipeline state `id` for native lists; the executor stores its state at
    /// `word` (0: none). False: nothing sent.
    pub fn pso12(&mut self, id: u32, word: u64, desc: vmmate_gpucmd::cmd::Pso12Desc) -> bool {
        if !self.runs_d3d12_mtl4() || desc.kind > 2 || desc.rtv_count > 8 || !word.is_multiple_of(8)
        {
            return false;
        }
        self.tx.push(&Ext::Pso12 { id, word, desc });
        true
    }

    /// `Ext::Va12`: D3D12 virtual addresses `va..va + len` are bytes `offset..` of buffer
    /// `buffer` (at creation, and again after a `BufferMemory` switch), with its
    /// `va12_flags`. False: nothing sent.
    pub fn va12(&mut self, va: u64, len: u64, buffer: u32, offset: u64, flags: u32) -> bool {
        if !self.runs_d3d12_mtl4()
            || buffer == 0
            || va.checked_add(len).is_none()
            || offset.checked_add(len).is_none()
        {
            return false;
        }
        self.tx.push(&Ext::Va12 {
            va,
            len,
            buffer,
            offset,
            flags,
        });
        true
    }

    pub fn executes_mesh(&self) -> bool {
        self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_MESH
    }

    /// Whether the consumer upscales with MetalFX (protocol 1.22 `Ext::Upscale`); the FFX
    /// and NGX front ends report no upscaler to the game otherwise.
    pub fn upscales(&self) -> bool {
        self.tx.prod.consumer_minor() >= 22
    }

    /// `Ext::Upscale` of front-end context `context` (an id from [`Recorder::alloc_id`],
    /// released with [`Recorder::destroy`]): `color` (and for temporal `depth`, `motion`,
    /// optional `exposure` / `reactive`) into `output`. Outside passes, after pending clears
    /// (they may target the inputs). Whether it was sent (false: an older consumer, or no
    /// color / output).
    pub fn upscale(
        &mut self,
        context: u32,
        (color, depth, motion): (u32, u32, u32),
        (exposure, reactive, output): (u32, u32, u32),
        params: vmmate_gpucmd::cmd::UpscaleParams,
    ) -> bool {
        if context == 0 || color == 0 || output == 0 || !self.upscales() {
            return false;
        }
        self.transfer(&Ext::Upscale {
            context,
            color,
            depth,
            motion,
            exposure,
            reactive,
            output,
            params,
        });
        true
    }

    /// The protocol minor the consumer advertises (0: none attached).
    pub fn consumer_minor(&self) -> u16 {
        self.tx.prod.consumer_minor()
    }

    /// HDR1: window `hwnd`'s Presents are encoded as `out` from the next one on
    /// (docs/designs/hdr-edr.md). `Ext::HdrOutput` goes out only when that differs from what
    /// this recorder last sent for the window (a window never sent is SDR, as the executor
    /// assumes), so an SDR title sends nothing and a change costs one record. Only to a
    /// consumer of [`vmmate_gpucmd::hdr::MINOR`].
    pub fn set_hdr(&mut self, hwnd: u64, out: vmmate_gpucmd::hdr::Output) {
        use vmmate_gpucmd::hdr;
        let at = self.hdr_sent.iter().position(|(h, _)| *h == hwnd);
        if at.map_or(hdr::Output::default(), |i| self.hdr_sent[i].1) == out {
            return;
        }
        if self.tx.prod.consumer_minor() < hdr::MINOR {
            return;
        }
        let words = out.meta.map(|m| m.pack());
        self.transfer(&Ext::HdrOutput {
            hwnd,
            space: out.space.wire(),
            meta: List::Slice(words.as_ref().map_or(&[][..], |w| &w[..])),
        });
        match (at, out.is_sdr()) {
            (Some(i), true) => {
                self.hdr_sent.remove(i);
            }
            (Some(i), false) => self.hdr_sent[i].1 = out,
            (None, true) => {}
            (None, false) => {
                if self.hdr_sent.len() >= hdr::WINDOWS {
                    self.hdr_sent.remove(0);
                }
                self.hdr_sent.push((hwnd, out));
            }
        }
    }

    /// GR1: window `hwnd`'s Presents are shown through `ramp` from the next one on (None:
    /// unchanged; docs/designs/gamma-ramps.md). `Ext::GammaRamp` goes out only when that
    /// differs from what this recorder last sent for the window, so a window that never had
    /// a ramp costs a compare. Only to a consumer of `MINOR_GAMMA` (
    /// asserted at most `VERSION_MINOR` in vmmate-gpucmd).
    pub fn set_gamma(
        &mut self,
        hwnd: u64,
        ramp: Option<&[u16; vmmate_gpucmd::cmd::gamma::ENTRIES]>,
    ) {
        let at = self.gamma_sent.iter().position(|(h, _)| *h == hwnd);
        if at.map(|i| &*self.gamma_sent[i].1) == ramp {
            return;
        }
        if self.tx.prod.consumer_minor() < vmmate_gpucmd::cmd::MINOR_GAMMA {
            return;
        }
        let words = ramp.map(vmmate_gpucmd::cmd::gamma::pack);
        self.transfer(&Ext::GammaRamp {
            hwnd,
            ramp: List::Slice(words.as_ref().map_or(&[][..], |w| &w[..])),
        });
        match (at, ramp) {
            (Some(i), Some(r)) => *self.gamma_sent[i].1 = *r,
            (Some(i), None) => {
                self.gamma_sent.remove(i);
            }
            (None, Some(r)) => {
                if self.gamma_sent.len() >= vmmate_gpucmd::cmd::gamma::WINDOWS {
                    self.gamma_sent.remove(0);
                }
                self.gamma_sent.push((hwnd, Box::new(*r)));
            }
            (None, None) => {}
        }
    }

    /// Whether a shader is bound to `stage`, one the executor cannot run yet (geometry,
    /// hull, domain): while any is, draws are skipped (and counted), not drawn wrongly.
    pub fn set_unexecuted_stage(&mut self, stage: ShaderStage, bound: bool) {
        let bit = match stage {
            ShaderStage::Geometry => 1,
            ShaderStage::Hull => 2,
            ShaderStage::Domain => 4,
            _ => return,
        };
        if bound {
            self.b.unexecuted |= bit;
        } else {
            self.b.unexecuted &= !bit;
        }
    }

    /// A new object id (never 0, never reused).
    pub fn alloc_id(&mut self) -> u32 {
        if let Some(ids) = &self.ids {
            return ids
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1)
                .max(1);
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    // ------------------------------------------------------------ data staging

    /// Allocates `len` bytes of upload heap, recycling completed ranges and, when full,
    /// submitting a fence and waiting (kicking) for the consumer to complete work.
    fn heap_alloc(&mut self, len: u64) -> Option<u64> {
        if self.is_chunk() {
            self.chunk_spoil("an upload heap allocation");
            return None;
        }
        if len > HEAP_CHUNK.min(self.heap.cap()) {
            return None;
        }
        for attempt in 0..WAIT_LIMIT {
            self.heap.retire(self.tx.prod.completed_fence());
            if let Some(off) = self.heap.alloc(len) {
                return Some(off);
            }
            if self.tx.broken {
                return None;
            }
            if attempt == 0 {
                if self.heap_prior == HeapPrior::GaveUp {
                    break;
                }
                // after with_heap_room's first full check: counted, and the heap fenced up to
                // what was allocated then; fence only what this create allocated since
                let fenced = self.heap_prior == HeapPrior::Fenced;
                if !fenced {
                    self.heap_full_waits += 1;
                }
                if !fenced || self.heap.unfenced() {
                    self.split_pass();
                    self.submit_fence_for(crate::bstats::col::SUBMIT_HEAP);
                }
            } else if let Some(oldest) = self.heap.oldest_fence()
                && self.tx.asynk.is_some()
            {
                self.tx.wait_cause = crate::bstats::col::FW_HEAP_NS;
                let done = self.tx.wait_async(oldest);
                self.tx.wait_cause = crate::bstats::col::FW_OTHER_NS;
                if done != Some(true) {
                    break;
                }
            } else {
                self.tx.kick();
                if attempt > 64 {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            }
        }
        eprintln!("vmmate-d3d: upload heap exhausted (GPU not completing fences)");
        None
    }

    /// Packs `up` for the stream: inline (borrowing `up.src` or packed into `tmp`) when
    /// small, else into the upload heap. `None` if `up` is malformed or the heap could not
    /// make room.
    fn stage<'s>(&mut self, up: &Upload<'s>, tmp: &'s mut Vec<u8>) -> Option<Data<'s>> {
        self.stage_volume(&Volume::flat(*up), tmp)
    }

    /// [`stage`](Self::stage) for a volume: rows and slices tightly packed.
    fn stage_volume<'s>(&mut self, v: &Volume<'s>, tmp: &'s mut Vec<u8>) -> Option<Data<'s>> {
        let total = v.total()?;
        if !v.valid() {
            return None;
        }
        let (src, row_bytes) = (v.slice.src, v.slice.row_bytes);
        debug_assert!(
            v.slices == 0
                || v.slice.rows == 0
                || (v.slices - 1) * v.depth_pitch
                    + (v.slice.rows - 1) * v.slice.src_pitch
                    + row_bytes
                    <= src.len()
        );
        // a chunk keeps every upload inline: the splice stages the large ones (a D3D11 chunk
        // takes none: staging can fence, and its splice may sit inside the chunk's pass)
        if total > INLINE_MAX && self.is_chunk11() {
            self.chunk_spoil("a large upload in a D3D11 chunk");
            return None;
        }
        if total <= INLINE_MAX || self.is_chunk() {
            if v.tight() {
                return Some(Data::Inline(&src[..total]));
            }
            tmp.clear();
            for s in v.rows() {
                tmp.extend_from_slice(&src[s..s + row_bytes]);
            }
            return Some(Data::Inline(tmp));
        }
        let off = self.heap_alloc(total as u64)?;
        let dst = self.heap_mem.as_ptr();
        for (i, s) in v.rows().enumerate() {
            let row = &src[s..s + row_bytes];
            // SAFETY: the allocation [off, off + total) lies inside the heap mapping and is
            // producer-owned until the next fence completes; `row` is app/CPU memory, so the
            // ranges do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    row.as_ptr(),
                    dst.add(off as usize + i * row_bytes),
                    row_bytes,
                )
            };
        }
        Some(Data::Heap {
            offset: off,
            len: total as u64,
        })
    }

    // ------------------------------------------------------------ object creation

    /// CreateBuffer. Initial data larger than one heap chunk follows as updates.
    pub fn create_buffer(
        &mut self,
        desc: vmmate_gpucmd::cmd::BufferDesc,
        init: Option<&[u8]>,
    ) -> u32 {
        self.cb_changed();
        let id = self.alloc_id();
        self.emit_placement(id);
        if self.dyncb_active()
            && desc.bind_flags == BIND_CONSTANT_BUFFER
            && desc.usage == 2
            && desc.misc_flags == 0
            && desc.size > 0
            && desc.size <= dyncb::MAX_CB_BYTES
        {
            self.dyncb.register(id, desc.size);
        } else if self.inline_on
            && desc.bind_flags == BIND_CONSTANT_BUFFER
            // DEFAULT (UpdateSubresource) or DYNAMIC (Map/Unmap: the whole contents
            // arrive at Unmap); FFXIV's per-draw constants are 16-512-byte DYNAMIC buffers.
            && (desc.usage == 0 || desc.usage == 2)
            && desc.size > 0
            && desc.size <= limits::INLINE_CONSTANTS
        {
            let mut bytes = vec![0u8; desc.size as usize];
            if let Some(i) = init {
                let n = i.len().min(bytes.len());
                bytes[..n].copy_from_slice(&i[..n]);
            }
            self.inline_cbs.insert(id, InlineCb { bytes, version: 1 });
        } else if desc.bind_flags & BIND_CONSTANT_BUFFER != 0 && super::prof::on() {
            // Diagnosis (profiling only): why a constant buffer is not inline.
            static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                eprintln!(
                    "vmmate-d3d: constant buffer {id} not inline: size {} bind {:#x} usage {} cpu {:#x} misc {:#x} (inline {})",
                    desc.size,
                    desc.bind_flags,
                    desc.usage,
                    desc.cpu_access,
                    desc.misc_flags,
                    self.inline_on
                );
            }
        }
        let mut tmp = std::mem::take(&mut self.scratch);
        let up = init.map(Upload::bytes);
        let data = match up {
            Some(u) if u.row_bytes as u64 <= HEAP_CHUNK => self.stage(&u, &mut tmp),
            _ => None,
        };
        self.tx.push(&Cmd::CreateBuffer {
            id,
            desc,
            init: data.unwrap_or_default(),
        });
        if let (Some(u), None) = (up, data) {
            self.update_buffer(id, 0, u.src);
        }
        self.scratch = tmp;
        id
    }

    /// CreateTexture2D with optional initial data per subresource (D3D11 order:
    /// mip-major within each array slice). `extents[i]` is subresource i's full box.
    pub fn create_texture2d(
        &mut self,
        desc: vmmate_gpucmd::cmd::Texture2DDesc,
        init: &[(Upload<'_>, Box3)],
    ) -> u32 {
        let id = self.alloc_id();
        self.emit_placement(id);
        let mut tmp = std::mem::take(&mut self.scratch);
        let first = init.first().copied();
        let data = match first {
            Some((u, _)) if u.total().is_some_and(|t| t as u64 <= HEAP_CHUNK) => {
                self.stage(&u, &mut tmp)
            }
            _ => None,
        };
        let staged = data.is_some();
        self.tx.push(&Cmd::CreateTexture2D {
            id,
            desc,
            row_pitch: if staged {
                first.map_or(0, |(u, _)| u.row_bytes as u32)
            } else {
                0
            },
            init: data.unwrap_or_default(),
        });
        self.scratch = tmp;
        for (i, (u, extent)) in init.iter().enumerate() {
            if i == 0 && staged {
                continue;
            }
            self.update_subresource(id, i as u32, None, *extent, u);
        }
        id
    }

    /// ImportSurface (protocol 1.9): the luma and chroma plane textures of an NV12 / P010
    /// texture over planes 0 and 1 of the consumer's IOSurface `surface`. None (nothing
    /// recorded) when the consumer is older.
    pub fn import_surface(
        &mut self,
        format: u32,
        width: u32,
        height: u32,
        surface: u32,
    ) -> Option<(u32, u32)> {
        if self.tx.prod.consumer_minor() < 9 {
            return None;
        }
        let (luma, chroma) = (self.alloc_id(), self.alloc_id());
        self.tx.push(&Ext::ImportSurface {
            luma,
            chroma,
            format,
            width,
            height,
            surface,
        });
        Some((luma, chroma))
    }

    /// Whether the consumer shares textures with the other consumers of the process
    /// (protocol 1.22: D3D11 shared resources between two devices).
    pub fn shares_textures(&self) -> bool {
        self.tx.prod.consumer_minor() >= 22
    }

    /// `Ext::ShareTexture` (protocol 1.22): texture `id` can be opened under `key` by
    /// another device's recorder ([`Recorder::open_shared_texture`]). False (nothing
    /// recorded) when the consumer is older or `id` is 0.
    pub fn share_texture(&mut self, id: u32, key: u64) -> bool {
        if id == 0 || !self.shares_textures() {
            return false;
        }
        self.tx.push(&Ext::ShareTexture { id, key });
        true
    }

    /// `Ext::OpenSharedTexture` (protocol 1.22): a new texture id over the texture shared
    /// under `key`. The sharer's recorder must have submitted its share first (the opener
    /// flushes it: [`Recorder::flush`]), else the consumer finds no such key.
    /// Marks this device as a producer or consumer of one more shared texture without a
    /// keyed mutex (D3D11_RESOURCE_MISC_SHARED); [`Recorder::unmark_plain_shared`] when it goes.
    pub fn mark_plain_shared(&mut self) {
        self.plain_shared = self.plain_shared.saturating_add(1);
    }

    /// One shared texture without a keyed mutex of this device is gone: with none left, Flush
    /// is a hint again.
    pub fn unmark_plain_shared(&mut self) {
        self.plain_shared = self.plain_shared.saturating_sub(1);
    }

    /// Whether Flush submits and waits (a live non-keyed shared texture on this device).
    pub fn flush_waits(&self) -> bool {
        self.plain_shared > 0
    }

    /// The app's ID3D11DeviceContext::Flush. A device with a shared texture that has no
    /// keyed mutex submits everything and waits for it: on Windows a producer's Flush,
    /// then the other device's commands, is how such a texture is handed over (one GPU
    /// queue), while two executors here run on separate Metal queues. Every other
    /// device takes the hint ([`Recorder::flush_hint`]).
    pub fn app_flush(&mut self) {
        if self.flush_waits() {
            let f = self.work_fence();
            self.wait_completed(f);
        } else {
            self.flush_hint();
        }
    }

    pub fn open_shared_texture(&mut self, key: u64) -> Option<u32> {
        if !self.shares_textures() {
            return None;
        }
        let id = self.alloc_id();
        self.tx.push(&Ext::OpenSharedTexture { id, key });
        Some(id)
    }

    /// PrewarmPipeline (protocol 1.10): draws will use the pipeline `state` describes
    /// (D3D12 CreateGraphicsPipelineState). An asynchronous executor gets it at once (when
    /// no pass is being recorded), so it builds the pipeline on its worker threads while the
    /// app goes on; an older consumer gets nothing.
    pub fn prewarm_pipeline(&mut self, state: PipelineState) {
        if self.tx.prod.consumer_minor() < 10 {
            return;
        }
        self.tx.push(&Ext::PrewarmPipeline { state });
        self.prewarm_kick();
    }

    /// PrewarmCompute (protocol 1.10): as [`Recorder::prewarm_pipeline`] for compute
    /// shader `id` (D3D12 CreateComputePipelineState).
    /// Whether the consumer binds typed UAVs at slots 16-31 apart from raw ones (protocol
    /// 1.14, `limits::TYPED_UAV_BASE`): a D3D12 compact layout then numbers them separately.
    pub fn splits_uavs(&self) -> bool {
        self.tx.prod.consumer_minor() >= 14
    }

    pub fn prewarm_compute(&mut self, id: u32) {
        if id == 0 || self.tx.prod.consumer_minor() < 10 {
            return;
        }
        self.tx.push(&Ext::PrewarmCompute { shader: id });
        self.prewarm_kick();
    }

    fn prewarm_kick(&mut self) {
        // (an asynchronous executor only: a wake is cheap and returns; a synchronous kick
        // would run the executor on the app's thread)
        if self.tx.asynk.is_some() && !self.in_pass {
            self.tx.commit_kick();
        }
    }

    /// CreateTexture1D (protocol 1.1) with optional initial data per subresource (one row
    /// each, D3D11 order); subresource 0 travels in the create, the rest as updates.
    pub fn create_texture1d(
        &mut self,
        desc: vmmate_gpucmd::cmd::Texture1DDesc,
        init: &[(Upload<'_>, Box3)],
    ) -> u32 {
        let id = self.alloc_id();
        self.emit_placement(id);
        let mut tmp = std::mem::take(&mut self.scratch);
        let data = match init.first() {
            Some((u, _)) if u.total().is_some_and(|t| t as u64 <= HEAP_CHUNK) => {
                self.stage(u, &mut tmp)
            }
            _ => None,
        };
        let staged = data.is_some();
        self.tx.push(&Ext::CreateTexture1D {
            id,
            desc,
            init: data.unwrap_or_default(),
        });
        self.scratch = tmp;
        for (i, (u, extent)) in init.iter().enumerate().skip(usize::from(staged)) {
            self.update_subresource(id, i as u32, None, *extent, u);
        }
        id
    }

    /// CreateTexture3D (protocol 1.1) with optional initial data per mip (D3D11 order);
    /// mip 0 travels in the create when it fits one heap chunk, the rest as 3D updates.
    pub fn create_texture3d(
        &mut self,
        desc: vmmate_gpucmd::cmd::Texture3DDesc,
        init: &[(Volume<'_>, Box3)],
    ) -> u32 {
        let id = self.alloc_id();
        self.emit_placement(id);
        let mut tmp = std::mem::take(&mut self.scratch);
        let first = init.first().copied();
        let data = match first {
            Some((v, _)) if v.total().is_some_and(|t| t as u64 <= HEAP_CHUNK) => {
                self.stage_volume(&v, &mut tmp)
            }
            _ => None,
        };
        let staged = data.is_some();
        let (row_pitch, depth_pitch) = match (staged, first) {
            (true, Some((v, _))) => (
                v.slice.row_bytes as u32,
                v.slice_bytes().unwrap_or(0) as u32,
            ),
            _ => (0, 0),
        };
        self.tx.push(&Ext::CreateTexture3D {
            id,
            desc,
            row_pitch,
            depth_pitch,
            init: data.unwrap_or_default(),
        });
        self.scratch = tmp;
        for (i, (v, extent)) in init.iter().enumerate().skip(usize::from(staged)) {
            self.update_volume(id, i as u32, None, *extent, v);
        }
        id
    }

    pub fn create_view(
        &mut self,
        kind: vmmate_gpucmd::cmd::ViewKind,
        desc: vmmate_gpucmd::cmd::ViewDesc,
    ) -> u32 {
        let id = self.alloc_id();
        if matches!(
            kind,
            vmmate_gpucmd::cmd::ViewKind::RenderTarget | vmmate_gpucmd::cmd::ViewKind::DepthStencil
        ) {
            self.view_resource.insert(id, desc.resource);
        }
        // a texture view of A8 stored as R8 arrives with R8 (vmmate-d3d `a8_view`), a buffer
        // view (dimension 1) with A8
        if self.a8_r8
            && kind == vmmate_gpucmd::cmd::ViewKind::RenderTarget
            && desc.format == A8_UNORM
            && desc.dimension == 1
        {
            self.a8_buffer_rtvs.insert(id, ());
        }
        self.tx.push(&Cmd::CreateView { id, kind, desc });
        id
    }

    /// Protocol 1.12 `CreateHeap`: a heap of `size` bytes for buffers or textures that
    /// resources are placed in ([`place_next`]). 0 when the consumer predates 1.12 (nothing is
    /// placed then).
    pub fn create_heap(&mut self, size: u64, textures: bool) -> u32 {
        if self.tx.prod.consumer_minor() < 12 || size == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.tx.push(&Ext::CreateHeap { id, size, textures });
        id
    }

    /// The consumer maps reserved textures (hello `PLACEMENT_SPARSE`: it runs
    /// `Ext::TilePool`, `ReserveTexture` and `TileMappings`).
    pub fn maps_tiles(&self) -> bool {
        self.gpu_hello()
            .is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::PLACEMENT_SPARSE != 0)
    }

    /// `Ext::TilePool`: tile memory of `size` bytes (a D3D12 heap's, whose executor heap is
    /// `heap`, 0: none). 0 when the consumer does not map tiles or the heap holds no whole tile.
    pub fn tile_pool(&mut self, size: u64, heap: u32) -> u32 {
        if !self.maps_tiles() || size < vmmate_gpucmd::cmd::TileRun::TILE_BYTES {
            return 0;
        }
        let id = self.alloc_id();
        self.tx.push(&Ext::TilePool { id, size, heap });
        id
    }

    /// `Ext::TileMappings` of reserved texture `resource`: `runs` mapped to pool `pool` (0: the
    /// runs unmap), as many records as the run count needs.
    pub fn tile_mappings(
        &mut self,
        resource: u32,
        pool: u32,
        runs: &[vmmate_gpucmd::cmd::TileRun],
    ) {
        if !self.maps_tiles() || resource == 0 {
            return;
        }
        // in order with the clears held back and the open pass (as `transfer`)
        self.flush_clears();
        self.end_pass();
        for chunk in runs.chunks(vmmate_gpucmd::cmd::limits::TILE_RUNS as usize) {
            self.tx.push(&Ext::TileMappings {
                resource,
                pool,
                runs: vmmate_gpucmd::List::Slice(chunk),
            });
        }
    }

    /// Sends the placement [`place_next`] (or reservation, [`reserve_next`]) left for this
    /// thread's next resource, if any.
    fn emit_placement(&mut self, id: u32) {
        if let Some((tile_w, tile_h, packed_mip)) = NEXT_RESERVE.take()
            && self.maps_tiles()
        {
            self.tx.push(&Ext::ReserveTexture {
                resource: id,
                tile_w,
                tile_h,
                packed_mip,
            });
        }
        if let Some((heap, offset, size)) = NEXT_PLACE.take()
            && heap != 0
            && self.tx.prod.consumer_minor() >= 12
        {
            self.tx.push(&Ext::Place {
                resource: id,
                heap,
                offset,
                size,
            });
        }
    }

    /// Whether the consumer applies view swizzles (protocol 1.11 `ViewSwizzle`).
    pub fn swizzles_views(&self) -> bool {
        self.tx.prod.consumer_minor() >= 11
    }

    /// Whether the consumer creates the packed 16-bit formats
    /// ([`vmmate_gpucmd::MINOR_PACKED16`]).
    pub fn packed16(&self) -> bool {
        self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_PACKED16
    }

    /// A shader resource view whose components read through `swizzle` (protocol 1.11
    /// `ViewSwizzle`, D3D12 component mappings; a 1.10 consumer reads the identity).
    pub fn create_view_swizzled(
        &mut self,
        desc: vmmate_gpucmd::cmd::ViewDesc,
        swizzle: [u8; 4],
    ) -> u32 {
        let id = self.alloc_id();
        if swizzle != vmmate_gpucmd::cmd::swizzle::IDENTITY && self.swizzles_views() {
            self.tx.push(&Ext::ViewSwizzle { view: id, swizzle });
        }
        self.tx.push(&Cmd::CreateView {
            id,
            kind: vmmate_gpucmd::cmd::ViewKind::ShaderResource,
            desc,
        });
        id
    }

    /// CreateUnorderedAccessView (protocol 1.3).
    pub fn create_uav(&mut self, desc: vmmate_gpucmd::cmd::UavDesc) -> u32 {
        let id = self.alloc_id();
        self.tx.push(&Ext::CreateUnorderedAccessView { id, desc });
        id
    }

    /// Protocol 1.19 descriptor heaps (bindless, d3d12.md 12.19-12.20) are executed.
    pub fn supports_heaps(&self) -> bool {
        self.tx.prod.consumer_minor() >= 19
    }

    /// `Ext::DescriptorHeap`: a heap of `count` null records (0 for an older consumer).
    pub fn descriptor_heap(&mut self, count: u32, samplers: bool) -> u32 {
        if !self.supports_heaps() || count == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.tx.push(&Ext::DescriptorHeap {
            id,
            count,
            samplers,
        });
        id
    }

    /// Destroys descriptor heap `id` (the executor keeps what the GPU may still read).
    pub fn destroy_descriptor_heap(&mut self, id: u32) {
        if id != 0 && self.supports_heaps() {
            self.tx.push(&Ext::DescriptorHeap {
                id,
                count: 0,
                samplers: false,
            });
        }
    }

    /// `Ext::HeapWrite`: records `first..` of heap `heap` (four words each), in batches of
    /// at most `limits::HEAP_WRITE_RECORDS`.
    pub fn heap_write(&mut self, heap: u32, first: u32, words: &[u32]) {
        use vmmate_gpucmd::cmd::{heap_record, limits};
        if heap == 0 || !self.supports_heaps() {
            return;
        }
        let per = limits::HEAP_WRITE_RECORDS as usize * heap_record::WORDS;
        for (k, chunk) in words.chunks(per).enumerate() {
            let Some(at) = u32::try_from(k * limits::HEAP_WRITE_RECORDS as usize)
                .ok()
                .and_then(|o| first.checked_add(o))
            else {
                return;
            };
            self.tx.push(&Ext::HeapWrite {
                heap,
                first: at,
                entries: List::Slice(chunk),
            });
        }
    }

    /// `Ext::HeapTables` for `stage`.
    /// The hull and domain stages only to a consumer that runs them (1.20; a 1.19 decoder
    /// refuses their tables).
    pub fn heap_tables(&mut self, stage: ShaderStage, res: u32, smp: u32, bases: &[u32]) {
        let tess_stage = matches!(stage, ShaderStage::Hull | ShaderStage::Domain);
        if self.supports_heaps() && (!tess_stage || self.executes_tessellation()) {
            self.tx.push(&Ext::HeapTables {
                stage,
                res,
                smp,
                bases: List::Slice(bases),
            });
        }
    }

    /// `Ext::UavCounter` (protocol 1.18; false for an older consumer, or ids 0): UAV `view`'s
    /// append / consume counter is the u32 at byte `offset` of buffer `buffer`.
    pub fn uav_counter(&mut self, view: u32, buffer: u32, offset: u32) -> bool {
        if view == 0 || buffer == 0 || self.tx.prod.consumer_minor() < 18 {
            return false;
        }
        self.tx.push(&Ext::UavCounter {
            view,
            buffer,
            offset,
        });
        true
    }

    pub fn create_shader(&mut self, stage: ShaderStage, dxbc: &[u8]) -> u32 {
        let id = self.alloc_id();
        if stage == ShaderStage::Compute && self.a8_r8 {
            self.a8_cs.insert(id, (dump_hash(dxbc), dxbc.into()));
        }
        let mut tmp = std::mem::take(&mut self.scratch);
        let data = self.stage(&Upload::bytes(dxbc), &mut tmp);
        self.tx.push(&Cmd::CreateShader {
            id,
            stage,
            dxbc: data.unwrap_or_default(),
        });
        self.scratch = tmp;
        id
    }

    /// CreateInputLayout: elements (offsets resolved) + the vertex shader DXBC whose input
    /// signature they match.
    pub fn create_input_layout(
        &mut self,
        elements: &[vmmate_gpucmd::cmd::InputElement<'_>],
        signature: &[u8],
    ) -> u32 {
        let id = self.alloc_id();
        let n = elements.len().min(limits::INPUT_ELEMENTS as usize);
        let mut tmp = std::mem::take(&mut self.scratch);
        let data = self.stage(&Upload::bytes(signature), &mut tmp);
        self.tx.push(&Cmd::CreateInputLayout {
            id,
            elements: List::Slice(&elements[..n]),
            signature: data.unwrap_or_default(),
        });
        self.scratch = tmp;
        id
    }

    pub fn create_blend_state(&mut self, desc: vmmate_gpucmd::cmd::BlendDesc) -> u32 {
        let id = self.alloc_id();
        self.tx.push(&Cmd::CreateBlendState { id, desc });
        if self.a8_r8 {
            self.blend_descs.insert(id, desc);
        }
        id
    }

    /// `format::a8_as_r8` (`VMMATE_D3D_A8_R8`, default on): A8_UNORM render targets are R8 textures.
    /// The device sets it once at creation; tests at will.
    pub fn set_a8_r8(&mut self, on: bool) {
        self.a8_r8 = on;
    }

    /// An A8_UNORM texture with D3D11 `bind` flags is stored as R8 on this device: counted in
    /// [`A8Exposure`]. True for the device's first one (the caller logs it).
    pub fn note_a8_texture(&mut self, bind: u32) -> bool {
        let e = &mut self.a8_exposure;
        e.textures += 1;
        e.rt += u64::from(bind & 0x20 != 0);
        e.uav += u64::from(bind & 0x80 != 0);
        e.srv += u64::from(bind & 0x8 != 0);
        e.textures == 1
    }

    /// UAV `view` of texture `texture` (shape `t`) is an A8_UNORM texture stored as R8: a
    /// dispatch that binds it logs an `a8-r8 dispatch` line ([`a8_dispatch_line`]).
    pub fn note_a8_uav(&mut self, view: u32, texture: u32, t: A8Texture) {
        if view != 0 {
            self.a8_uavs.insert(view, (texture, t));
        }
    }

    /// The compute UAV slots that hold an A8 UAV (0 without any: no lookup).
    fn a8_cs_mask(&self) -> u32 {
        if self.a8_uavs.is_empty() {
            return 0;
        }
        self.b
            .cs
            .uavs
            .iter()
            .enumerate()
            .filter(|&(_, v)| *v != 0 && self.a8_uavs.contains_key(v))
            .fold(0, |m, (i, _)| m | 1 << i)
    }

    /// A dispatch binds an A8 UAV (`cs_a8_uavs` set): one `a8-r8 dispatch` line per (compute
    /// shader, texture) pair, the first [`A8_UAV_LINES`] per device, then one line saying the
    /// rest are not logged.
    #[cold]
    fn note_a8_dispatch(&mut self) {
        let Some((hash, dxbc)) = self.a8_cs.get(&self.b.cs.shader).cloned() else {
            return;
        };
        let device = self.a8_exposure.device;
        let mut bits = self.cs_a8_uavs;
        while bits != 0 {
            let slot = bits.trailing_zeros();
            bits &= bits - 1;
            let Some(&(texture, t)) = self.a8_uavs.get(&self.b.cs.uavs[slot as usize]) else {
                continue;
            };
            if self.a8_dispatch_lines > A8_UAV_LINES
                || !self.a8_dispatch_seen.insert((hash, texture))
            {
                continue;
            }
            self.a8_dispatch_lines += 1;
            self.a8_lines.push(if self.a8_dispatch_lines > A8_UAV_LINES {
                format!(
                    "a8-r8 device={device} more A8 UAV dispatches: not logged (first {A8_UAV_LINES} shown)"
                )
            } else {
                a8_dispatch_line(device, hash, slot, &t, &dxbc)
            });
        }
    }

    /// The `a8-r8` lines recorded since the last call, for the caller to log outside the lock.
    pub fn take_a8_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.a8_lines)
    }

    /// The device's A8-as-R8 summary line (key=value words, scripts/d3d_evidence.py's
    /// `a8-r8 summary` rule), or None when nothing touched A8-as-R8 on it.
    pub fn a8_summary(&self) -> Option<String> {
        self.a8_counts().map(|s| s.to_string())
    }

    fn a8_counts(&self) -> Option<A8Summary> {
        let e = self.a8_exposure;
        if e.textures == 0 && self.a8_derived_blends == 0 && self.a8_refused_draws == 0 {
            return None;
        }
        Some(A8Summary {
            exposure: e,
            derived_blends: self.a8_derived_blends,
            refused_draws: self.a8_refused_draws,
        })
    }

    /// The summary for the device's one summary line, at most once per recorder: its release
    /// or process detach, whichever comes first, takes it (both under the recorder's lock, so
    /// never both). None when already taken or nothing touched A8-as-R8.
    pub fn take_a8_summary(&mut self) -> Option<A8Summary> {
        if self.a8_summary_taken {
            return None;
        }
        let s = self.a8_counts()?;
        self.a8_summary_taken = true;
        Some(s)
    }

    /// Blend state `id`'s D3D11.1 description enables a logic op (A8-as-R8 targets refuse
    /// it, [`a8_blend`]).
    pub fn blend_has_logic_op(&mut self, id: u32) {
        if id != 0 {
            self.logic_op_blends.insert(id, ());
        }
    }

    /// Bit n: render target n is an A8_UNORM view stored as R8 (`format::a8_as_r8`; its
    /// Target keeps the app's A8 format).
    fn a8_targets(&self) -> u8 {
        if !self.a8_r8 {
            return 0;
        }
        self.targets[..self.n_targets]
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.view != 0 && t.format == A8_UNORM && !self.a8_buffer_rtvs.contains_key(&t.view)
            })
            .fold(0, |m, (n, _)| m | (1 << n))
    }

    /// The blend state id a draw sends: the app's, or the one [`a8_blend`] derives
    /// for the bound A8-as-R8 targets (created once per pair). None refuses the draw.
    ///
    /// Every draw entry point (draw, draw_indexed, draw_auto, and any new one such as
    /// indirect draws) must call this before `sync` and skip the draw on None: `sync` falls
    /// back to the app's state, so a draw that skips the check silently draws a refused
    /// state wrongly.
    fn draw_blend(&mut self) -> Option<u32> {
        use vmmate_gpucmd::cmd::{BlendDesc, RtBlend};
        let (id, a8) = (self.b.pso.blend, self.a8_targets());
        if a8 == 0 {
            return Some(id);
        }
        // the derived states and the app's descriptions live in the device recorder
        if self.is_chunk() {
            self.chunk_spoil("an A8-as-R8 render target");
            return None;
        }
        if let Some(&d) = self.a8_blends.get(&(id, a8)) {
            return d;
        }
        let desc = match (id, self.blend_descs.get(&id)) {
            // D3D11's default blend state
            (0, _) => BlendDesc {
                targets: [RtBlend {
                    enable: false,
                    src: 2,
                    dst: 1,
                    op: 1,
                    src_alpha: 2,
                    dst_alpha: 1,
                    op_alpha: 1,
                    write_mask: 0xf,
                }; 8],
                ..Default::default()
            },
            (_, Some(d)) => *d,
            // created before this recorder kept descriptions: used as is
            (_, None) => return Some(id),
        };
        let ext = self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_BLEND_EXT;
        let logic_op = self.logic_op_blends.contains_key(&id);
        let derived = match a8_blend(&desc, a8, logic_op, ext) {
            Ok(None) => Some(id),
            Ok(Some(desc)) => {
                let new = self.alloc_id();
                self.tx.push(&Cmd::CreateBlendState { id: new, desc });
                self.a8_derived_blends += 1;
                Some(new)
            }
            Err(class) => {
                let bit = if logic_op { 1 } else { 2 };
                if self.a8_logged & bit == 0 {
                    self.a8_logged |= bit;
                    eprintln!(
                        "vmmate-d3d: A8_UNORM render target (VMMATE_D3D_A8_R8) with {class}: draws refused"
                    );
                }
                None
            }
        };
        self.a8_blends.insert((id, a8), derived);
        derived
    }

    pub fn create_rasterizer_state(&mut self, desc: vmmate_gpucmd::cmd::RasterizerDesc) -> u32 {
        let id = self.alloc_id();
        self.tx.push(&Cmd::CreateRasterizerState { id, desc });
        id
    }

    pub fn create_depth_stencil_state(
        &mut self,
        desc: vmmate_gpucmd::cmd::DepthStencilDesc,
    ) -> u32 {
        let id = self.alloc_id();
        self.tx.push(&Cmd::CreateDepthStencilState { id, desc });
        id
    }

    pub fn create_sampler(&mut self, desc: vmmate_gpucmd::cmd::SamplerDesc) -> u32 {
        let id = self.alloc_id();
        self.tx.push(&Cmd::CreateSampler { id, desc });
        id
    }

    /// The object is gone (its last COM reference was released).
    pub fn destroy(&mut self, id: u32) {
        self.cb_changed();
        self.inline_cbs.remove(&id);
        if self.dyncb.contains(id) {
            let wf = self.work_fence();
            let old = self.dyncb.remove(id, wf);
            self.invalidate_cb_shadows(id, old);
        }
        self.dyncb.materialized_shadow.remove(&id);
        self.view_resource.remove(&id);
        self.a8_buffer_rtvs.remove(&id);
        self.a8_uavs.remove(&id);
        self.a8_cs.remove(&id);
        self.so_infos.remove(&id);
        self.so_filled.remove(&id);
        self.root_vas.remove(&id);
        if let Some(m) = self.stage_shapes.as_mut() {
            m.remove(&id);
        }
        if self.blend_descs.remove(&id).is_some() {
            self.logic_op_blends.remove(&id);
            let derived: Vec<(u32, u8)> = self
                .a8_blends
                .keys()
                .filter(|k| k.0 == id)
                .copied()
                .collect();
            for k in derived {
                if let Some(Some(d)) = self.a8_blends.remove(&k)
                    && d != id
                {
                    self.tx.push(&Cmd::Destroy { id: d });
                }
            }
        }
        if id != 0 {
            self.tx.push(&Cmd::Destroy { id });
        }
    }

    // ------------------------------------------------------------ updates

    /// UpdateSubresource of a buffer: `data` lands at byte `offset`.
    pub fn update_buffer(&mut self, id: u32, offset: u32, data: &[u8]) {
        #[cfg(test)]
        self.test_op(TestOp::UpdateBuffer(
            id,
            offset,
            data[..data.len().min(16)].to_vec(),
        ));
        super::prof::done(super::prof::Ev::Upload, super::prof::start(), data.len());
        self.update_bytes += data.len() as u64;
        crate::bstats::add(crate::bstats::col::COPY_BYTES, data.len() as u64);
        crate::bstats::add(crate::bstats::col::COPY_UPDATE_BYTES, data.len() as u64);
        if self.dyncb.contains(id) {
            self.materialize(id);
        }
        if let Some(shadow) = self.dyncb.materialized_shadow.get_mut(&id) {
            let start = (offset as usize).min(shadow.len());
            let n = data.len().min(shadow.len() - start);
            shadow[start..start + n].copy_from_slice(&data[..n]);
        }
        self.chunk_pull_inline(id);
        let copy = |d: &mut [u8]| {
            d.copy_from_slice(&data[..d.len()]);
            Ok::<(), ()>(())
        };
        if self.inline_write(id, offset, data.len(), copy).is_some() {
            return;
        }
        let mut tmp = std::mem::take(&mut self.scratch);
        for (i, chunk) in data.chunks(HEAP_CHUNK as usize).enumerate() {
            let left = offset.saturating_add((i as u64 * HEAP_CHUNK) as u32);
            let dst_box = Box3 {
                left,
                top: 0,
                front: 0,
                right: left.saturating_add(chunk.len() as u32),
                bottom: 1,
                back: 1,
            };
            if let Some(d) = self.stage(&Upload::bytes(chunk), &mut tmp) {
                self.tx.push(&Cmd::UpdateSubresource {
                    id,
                    subresource: 0,
                    dst_box: Some(dst_box),
                    row_pitch: chunk.len() as u32,
                    depth_pitch: chunk.len() as u32,
                    data: d,
                });
            }
        }
        self.scratch = tmp;
    }

    /// [`update_buffer`](Self::update_buffer) of an inline constant buffer whose `len` bytes
    /// `fill` writes in place, straight into the buffer's contents (UPD1-B: the app's bytes are
    /// copied once). None, with nothing done, when `id` is not an inline constant buffer. A
    /// fill that fails part way leaves what it wrote (as a fault in the Windows runtime's copy
    /// into the renamed buffer would) and the buffer counts as updated, so the next draw sends
    /// exactly the contents recorded here.
    pub fn update_inline_with<E>(
        &mut self,
        id: u32,
        offset: u32,
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Option<Result<(), E>> {
        self.chunk_pull_inline(id);
        if !self.inline_cbs.contains_key(&id) {
            return None;
        }
        let t = super::prof::start();
        let r = self.inline_write(id, offset, len, fill)?;
        #[cfg(test)]
        {
            let head = self.inline_bytes(id, offset, len.min(16)).to_vec();
            self.test_op(TestOp::UpdateBuffer(id, offset, head));
        }
        super::prof::done(super::prof::Ev::Upload, t, len);
        self.update_bytes += len as u64;
        crate::bstats::add(crate::bstats::col::COPY_BYTES, len as u64);
        crate::bstats::add(crate::bstats::col::COPY_UPDATE_BYTES, len as u64);
        Some(r)
    }

    /// The write of an update of inline constant buffer `id`: `fill` gets the part of
    /// [offset, offset + len) inside the buffer. None when `id` is not inline.
    fn inline_write<E>(
        &mut self,
        id: u32,
        offset: u32,
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Option<Result<(), E>> {
        let c = self.inline_cbs.get_mut(&id)?;
        let start = (offset as usize).min(c.bytes.len());
        let n = len.min(c.bytes.len() - start);
        let r = fill(&mut c.bytes[start..start + n]);
        // a chunk's copy of the device's contents (version 0, or written by the device at a
        // marker: external) may be stale: only a whole write makes it the chunk's own (a fill
        // that failed part way is a partial write)
        let whole = start == 0 && n == c.bytes.len() && r.is_ok();
        let stale = match self.tx.chunk.as_mut() {
            Some(k) if whole => {
                k.own(id);
                false
            }
            Some(k) => c.version == 0 || k.is_external(id),
            None => false,
        };
        c.version += 1;
        self.inline_updates += 1;
        self.mark_cbs_bound_to(id);
        if stale {
            self.chunk_spoil("a partial update of an inline constant buffer");
        }
        Some(r)
    }

    /// Whether buffer `id` is an inline constant buffer (its contents live here).
    pub fn is_inline(&self, id: u32) -> bool {
        self.inline_cbs.contains_key(&id)
    }

    /// Disables the dynamic constant-buffer ring on this recorder (e.g. for providers like
    /// `vmmate-d3d-ndll` that do not wire `map_dyncb`/`unmap_dyncb`).
    pub fn disable_dyncb(&mut self) {
        self.dyncb_disabled = true;
    }

    /// Whether the zero-copy dynamic constant-buffer ring is active on this recorder.
    pub fn dyncb_active(&self) -> bool {
        !self.dyncb_disabled
            && dyncb_ring()
            && self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_CB_RANGE_SIZE
            && !self.is_chunk()
    }

    /// Whether buffer `id` is backed by the zero-copy dynamic constant-buffer ring.
    pub fn is_dyncb(&self, id: u32) -> bool {
        self.dyncb.contains(id)
    }

    /// Clears sent CB shadows referencing logical buffer `id` or its old slab slice so the
    /// next draw/dispatch re-binds the updated source.
    fn invalidate_cb_shadows(&mut self, id: u32, old_slice: Option<dyncb::Slice>) {
        self.cb_changed();
        for s in 0..STAGES {
            for slot in 0..CBS {
                let hit_logical =
                    self.b.cbs[s][slot].buffer == id || self.sent_cbs[s][slot].buffer == id;
                let hit_slice = old_slice.is_some_and(|sl| {
                    self.sent_cbs[s][slot].buffer == sl.slab_id
                        && self.sent_cbs[s][slot].offset >= sl.offset
                        && self.sent_cbs[s][slot].offset < sl.offset.saturating_add(sl.size)
                });
                if hit_logical || hit_slice {
                    self.sent_cbs[s][slot] = Cb::default();
                    self.dirty_cbs[s] |= 1 << slot;
                }
            }
        }
        for slot in 0..CBS {
            if self.b.cs.cbs[slot].buffer == id || self.sent_cs.cbs[slot].buffer == id {
                self.sent_cs.cbs[slot] = Cb::default();
                self.sent_inline_cs[slot] = 0;
            }
        }
    }

    /// Allocates a 256-byte-aligned slice of `byte_width` bytes from the dynamic CB slab ring,
    /// rolling over, fence-recycling, or growing within `max_slabs`. Returns `None` on
    /// exhaustion/OOM/timeout so the caller can fall back without failing `Map`.
    fn dyncb_alloc_slice(
        &mut self,
        byte_width: u32,
        alloc: &mut impl FnMut(usize) -> Option<Mapping>,
    ) -> Option<dyncb::Slice> {
        if let Some(s) = self.dyncb.try_bump_active(byte_width) {
            return Some(s);
        }
        let stride = byte_width.max(1).next_multiple_of(dyncb::SLICE_ALIGN) as usize;
        let prev_active = self.dyncb.active.take();
        // Capture `work_fence` before allocating a new slab (creating the new slab emits
        // CreateBuffer/BufferMemory/CbSlab which do not read `prev_active`).
        let prev_wf = if let Some(prev) = prev_active {
            let wf = self.work_fence();
            self.dyncb.slabs[prev].retire_fence = self.dyncb.slabs[prev].retire_fence.max(wf);
            wf
        } else {
            0
        };
        let done = self.completed_fence();
        if let Some(idx) = self.dyncb.find_ready_slab(done, stride) {
            self.dyncb.slabs[idx].cursor = 0;
            self.dyncb.slabs[idx].retire_fence = 0;
            self.dyncb.active = Some(idx);
            self.dyncb.slabs_reused += 1;
        } else if self.dyncb.slabs.len() < self.dyncb.max_slabs {
            let want = self.dyncb.slab_bytes.max(stride);
            let mem = alloc(want).filter(|m| {
                m.len() >= stride
                    && (m.as_ptr() as u64).is_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN)
                    && (m.len() as u64).is_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN)
            })?;
            let slab_id = self.alloc_id();
            let desc = vmmate_gpucmd::cmd::BufferDesc {
                size: mem.len() as u32,
                bind_flags: BIND_CONSTANT_BUFFER,
                usage: 2,
                cpu_access: 0x10000,
                ..Default::default()
            };
            self.tx.push(&Cmd::CreateBuffer {
                id: slab_id,
                desc,
                init: Data::None,
            });
            self.tx.push(&Ext::BufferMemory {
                buffer: slab_id,
                addr: mem.as_ptr() as u64,
                len: mem.len() as u64,
            });
            self.tx.push(&Ext::CbSlab { buffer: slab_id });
            crate::retire2::add(crate::retire2::Kind::Dyn, mem.len());
            let idx = self.dyncb.slabs.len();
            self.dyncb.slabs.push(dyncb::Slab {
                id: slab_id,
                mem,
                cursor: 0,
                retire_fence: 0,
                pinned: 0,
                mapped: 0,
            });
            self.dyncb.active = Some(idx);
            self.dyncb.slabs_made += 1;
        } else if let Some(victim) = self.dyncb.pick_wait_victim(stride) {
            let pinned_ids = self.dyncb.unmapped_pinned_on(victim);
            for pid in pinned_ids {
                self.materialize(pid);
            }
            if self.dyncb.slabs[victim].pinned == 0 && self.dyncb.slabs[victim].mapped == 0 {
                let target = self.dyncb.slabs[victim].retire_fence;
                self.dyncb.waits += 1;
                if self.wait_dyn_for(target, crate::bstats::col::FW_MAPDYN_NS)
                    && self.dyncb.slabs[victim].pinned == 0
                    && self.dyncb.slabs[victim].mapped == 0
                {
                    self.dyncb.slabs[victim].cursor = 0;
                    self.dyncb.slabs[victim].retire_fence = 0;
                    self.dyncb.active = Some(victim);
                    self.dyncb.slabs_reused += 1;
                }
            }
        }
        let new_idx = self.dyncb.active?;
        let slice = self.dyncb.try_bump_active(byte_width)?;
        if let Some(old_idx) = prev_active
            && old_idx != new_idx
            && self.dyncb.slabs[old_idx].pinned > 0
        {
            let ids = self.dyncb.unmapped_pinned_on(old_idx);
            for rid in ids {
                if self.dyncb.relocate_to_active(rid, prev_wf) {
                    self.mark_cbs_bound_to(rid);
                }
            }
        }
        Some(slice)
    }

    /// Maps a dynamic constant-buffer ring entry for `WRITE_DISCARD` (`discard == true`) or
    /// `WRITE_NO_OVERWRITE` (`discard == false`). Returns `SyncShadow(bytes)` if `id` was
    /// materialized out of the ring and the COM shadow (`b.data`) must be refreshed before
    /// falling through to `map_shadow`.
    pub fn map_dyncb(
        &mut self,
        id: u32,
        discard: bool,
        initial: &[u8],
        mut alloc: impl FnMut(usize) -> Option<Mapping>,
    ) -> dyncb::MapResult {
        if !self.dyncb.contains(id) {
            return match self.dyncb.materialized_shadow.remove(&id) {
                Some(bytes) => dyncb::MapResult::SyncShadow(bytes),
                None => dyncb::MapResult::None,
            };
        }
        if !discard
            && let Some(e) = self.dyncb.entries.get_mut(&id)
            && let Some(s) = e.cur
        {
            if !e.mapped {
                e.mapped = true;
                self.dyncb.slabs[s.slab_idx].mapped += 1;
            }
            return dyncb::MapResult::Mapped(self.dyncb.slice_ptr(s));
        }
        let wf = self.work_fence();
        let Some((byte_width, old_slice)) = self.dyncb.detach_slice(id, wf) else {
            return dyncb::MapResult::None;
        };
        let Some(slice) = self.dyncb_alloc_slice(byte_width, &mut alloc) else {
            self.dyncb.fallbacks += 1;
            self.materialize(id);
            self.invalidate_cb_shadows(id, old_slice);
            return match self.dyncb.materialized_shadow.remove(&id) {
                Some(bytes) => dyncb::MapResult::SyncShadow(bytes),
                None => dyncb::MapResult::None,
            };
        };
        let ptr = self.dyncb.slice_ptr(slice);
        if !discard {
            let n = initial.len().min(byte_width as usize);
            // SAFETY: freshly allocated `byte_width` bytes inside the slab mapping.
            unsafe {
                if n > 0 {
                    std::ptr::copy_nonoverlapping(initial.as_ptr(), ptr, n);
                }
                if n < byte_width as usize {
                    std::ptr::write_bytes(ptr.add(n), 0, byte_width as usize - n);
                }
            }
        }
        if let Some(e) = self.dyncb.entries.get_mut(&id) {
            e.cur = Some(slice);
            e.mapped = true;
            e.version += 1;
            self.dyncb.slabs[slice.slab_idx].pinned += 1;
            self.dyncb.slabs[slice.slab_idx].mapped += 1;
        }
        self.mark_cbs_bound_to(id);
        dyncb::MapResult::Mapped(ptr)
    }

    /// Materializes `id` if it is still in the dynamic CB ring and takes any pending shadow
    /// bytes so a legacy `Map` (`WRITE`, `READ_WRITE`, `READ`) can refresh COM `b.data`.
    pub fn take_dyncb_shadow(&mut self, id: u32) -> Option<Vec<u8>> {
        if self.dyncb.contains(id) {
            self.materialize(id);
        }
        self.dyncb.materialized_shadow.remove(&id)
    }

    /// Unmaps a dynamic constant-buffer ring entry; returns `true` if handled.
    pub fn unmap_dyncb(&mut self, id: u32) -> bool {
        let Some(e) = self.dyncb.entries.get_mut(&id) else {
            return false;
        };
        if !e.mapped {
            return false;
        }
        e.mapped = false;
        let Some(slice) = e.cur else {
            return true;
        };
        self.dyncb.slabs[slice.slab_idx].mapped =
            self.dyncb.slabs[slice.slab_idx].mapped.saturating_sub(1);
        if Some(slice.slab_idx) != self.dyncb.active {
            let wf = self.work_fence();
            if self.dyncb.relocate_to_active(id, wf) {
                self.mark_cbs_bound_to(id);
            } else {
                self.dyncb.slabs[slice.slab_idx].retire_fence =
                    self.dyncb.slabs[slice.slab_idx].retire_fence.max(wf);
            }
        }
        true
    }

    /// Materializes every live dynamic CB ring entry (before splicing a deferred-context chunk
    /// that binds logical buffer IDs directly).
    pub(super) fn materialize_all_dyncb(&mut self) {
        if self.dyncb.is_empty() {
            return;
        }
        let ids = self.dyncb.live_entry_ids();
        for id in ids {
            self.materialize(id);
        }
    }

    /// Test-only: configure slab size and maximum slab count for rollover/fence tests.
    #[cfg(test)]
    pub fn configure_dyncb_for_test(&mut self, slab_bytes: usize, max_slabs: usize) {
        self.dyncb.slab_bytes = slab_bytes;
        self.dyncb.max_slabs = max_slabs;
    }

    /// The bytes [offset, offset + len) of inline constant buffer `id` (clamped to the buffer;
    /// empty when `id` is not inline).
    pub fn inline_bytes(&self, id: u32, offset: u32, len: usize) -> &[u8] {
        let Some(c) = self.inline_cbs.get(&id) else {
            return &[];
        };
        let start = (offset as usize).min(c.bytes.len());
        &c.bytes[start..start + len.min(c.bytes.len() - start)]
    }

    /// Buffer `id` stops being an inline constant buffer: its contents go to the
    /// executor's buffer (before whatever uses it there next), and every later update
    /// takes the normal path. Slots bound to it are re-sent as buffers.
    fn materialize(&mut self, id: u32) {
        self.cb_changed();
        if self.dyncb.contains(id) {
            let bytes = self.dyncb.copy_out(id);
            let wf = self.work_fence();
            let old = self.dyncb.remove(id, wf);
            if let Some(bytes) = bytes {
                self.update_buffer(id, 0, &bytes);
                self.dyncb.materialized_shadow.insert(id, bytes);
            }
            self.invalidate_cb_shadows(id, old);
            self.materialized += 1;
            return;
        }
        self.chunk_pull_inline(id);
        let Some(c) = self.inline_cbs.remove(&id) else {
            return;
        };
        if self.is_chunk() {
            if c.version == 0 {
                self.chunk_spoil("an inline constant buffer it did not write, materialised");
            }
            self.chunk_materialized(id);
        }
        self.update_buffer(id, 0, &c.bytes);
        for s in 0..STAGES {
            for slot in 0..CBS {
                if self.sent_cbs[s][slot].buffer == id {
                    self.sent_cbs[s][slot] = Cb::default();
                    self.dirty_cbs[s] |= 1 << slot;
                }
            }
        }
        // compute slots that got its bytes take the buffer at the next dispatch
        for slot in 0..CBS {
            if self.sent_cs.cbs[slot].buffer == id {
                self.sent_cs.cbs[slot] = Cb::default();
            }
        }
        self.materialized += 1;
    }

    /// Constant-buffer slots bound to buffer `id` must be compared again at the next draw
    /// (its inline contents changed).
    fn mark_cbs_bound_to(&mut self, id: u32) {
        self.cb_changed();
        for s in 0..STAGES {
            for slot in 0..CBS {
                if self.b.cbs[s][slot].buffer == id {
                    self.dirty_cbs[s] |= 1 << slot;
                }
            }
        }
    }

    /// UpdateSubresource of a texture subresource. `dst_box` as given by the app (None =
    /// whole subresource), `extent` = the subresource's full box (for splitting). The data
    /// is sent tightly packed (row pitch = `up.row_bytes`).
    pub fn update_subresource(
        &mut self,
        id: u32,
        subresource: u32,
        dst_box: Option<Box3>,
        extent: Box3,
        up: &Upload<'_>,
    ) {
        self.update_volume(id, subresource, dst_box, extent, &Volume::flat(*up));
    }

    /// UpdateSubresource of a 3D texture subresource (or any texture: a flat volume).
    /// Sent tightly packed (row pitch = `row_bytes`, depth pitch = one packed slice); more
    /// than one heap chunk is split into groups of whole slices, and slices larger than a
    /// chunk into bands of rows, each with its own box. Any clear held on a bound view of
    /// `id` is emitted first so the next pass does not clear over the upload.
    pub fn update_volume(
        &mut self,
        id: u32,
        subresource: u32,
        dst_box: Option<Box3>,
        extent: Box3,
        v: &Volume<'_>,
    ) {
        let (Some(total), Some(slice_bytes)) = (v.total(), v.slice_bytes()) else {
            return;
        };
        if total == 0 || !v.valid() {
            return;
        }
        if self.clear_held_on(id) {
            self.flush_clears();
        }
        #[cfg(test)]
        self.test_op(TestOp::Update(
            id,
            subresource,
            dst_box,
            v.slice.src[..v.slice.src.len().min(16)].to_vec(),
        ));
        super::prof::done(super::prof::Ev::Upload, super::prof::start(), total);
        self.update_bytes += total as u64;
        crate::bstats::add(crate::bstats::col::COPY_BYTES, total as u64);
        crate::bstats::add(crate::bstats::col::COPY_UPDATE_BYTES, total as u64);
        let up = &v.slice;
        let mut tmp = std::mem::take(&mut self.scratch);
        if total as u64 <= HEAP_CHUNK {
            if let Some(d) = self.stage_volume(v, &mut tmp) {
                self.tx.push(&Cmd::UpdateSubresource {
                    id,
                    subresource,
                    dst_box,
                    row_pitch: up.row_bytes as u32,
                    depth_pitch: slice_bytes as u32,
                    data: d,
                });
            }
            self.scratch = tmp;
            return;
        }
        let b = dst_box.unwrap_or(extent);
        if v.slices > 1 && slice_bytes as u64 <= HEAP_CHUNK {
            // Groups of whole slices.
            let group = (HEAP_CHUNK as usize / slice_bytes).max(1);
            let mut z = 0;
            while z < v.slices {
                let n = group.min(v.slices - z);
                let part = Volume {
                    slice: Upload {
                        src: &up.src[z * v.depth_pitch..],
                        ..*up
                    },
                    slices: n,
                    depth_pitch: v.depth_pitch,
                };
                let front = b.front.saturating_add(z as u32);
                let back = front.saturating_add(n as u32).min(b.back);
                if let Some(d) = self.stage_volume(&part, &mut tmp) {
                    self.tx.push(&Cmd::UpdateSubresource {
                        id,
                        subresource,
                        dst_box: Some(Box3 { front, back, ..b }),
                        row_pitch: up.row_bytes as u32,
                        depth_pitch: slice_bytes as u32,
                        data: d,
                    });
                }
                z += n;
            }
            self.scratch = tmp;
            return;
        }
        // Bands of whole data rows within each slice.
        let band = ((HEAP_CHUNK as usize) / up.row_bytes.max(1)).max(1);
        for z in 0..v.slices {
            let (front, back) = if v.slices == 1 {
                (b.front, b.back)
            } else {
                let f = b.front.saturating_add(z as u32);
                (f, f.saturating_add(1))
            };
            let mut row = 0;
            while row < up.rows {
                let n = band.min(up.rows - row);
                let part = Upload {
                    src: &up.src[z * v.depth_pitch + row * up.src_pitch..],
                    rows: n,
                    ..*up
                };
                let top = b.top.saturating_add(row as u32 * up.block);
                let bottom = top.saturating_add(n as u32 * up.block).min(b.bottom);
                if let Some(d) = self.stage(&part, &mut tmp) {
                    self.tx.push(&Cmd::UpdateSubresource {
                        id,
                        subresource,
                        dst_box: Some(Box3 {
                            top,
                            bottom,
                            front,
                            back,
                            ..b
                        }),
                        row_pitch: up.row_bytes as u32,
                        depth_pitch: (n * up.row_bytes) as u32,
                        data: d,
                    });
                }
                row += n;
            }
        }
        self.scratch = tmp;
    }

    // ------------------------------------------------------------ transfers (1.1)

    /// DiscardResource / DiscardView of texture or RTV/DSV `id` (`Ext::Discard`, protocol
    /// 1.15; nothing for an older consumer, or id 0). Ordered like a transfer: pending clears
    /// first (a clear before the discard is overridden by it, not the other way round),
    /// then the pass ends (the stream never discards an attachment of an open pass; the
    /// consumer continues the pass's encoder when the next pass has the same targets).
    pub fn discard(&mut self, id: u32) {
        #[cfg(test)]
        self.test_op(TestOp::Discard(id));
        if id == 0 || self.tx.prod.consumer_minor() < 15 {
            return;
        }
        if self.in_pass && self.persist_active() && !self.is_bound_target(id) {
            self.tx.push(&Ext::Discard { id });
        } else {
            self.transfer(&Ext::Discard { id });
        }
    }

    /// `Ext::ResolveHint` (protocol 1.17; nothing for an older consumer): the next pass to
    /// begin renders multisampled texture `src`, and the stream's next command touching a
    /// resource after it is ResolveSubresource of `src` into `dst`'s `dst_subresource`
    /// (the caller guarantees it: draws, state and clears of that pass's attachments
    /// between). A hint: it ends no pass and flushes no clear.
    pub fn resolve_hint(&mut self, src: u32, dst: u32, dst_subresource: u32) {
        if src == 0 || dst == 0 || self.tx.prod.consumer_minor() < 17 {
            return;
        }
        self.tx.push(&Ext::ResolveHint {
            src,
            dst,
            dst_subresource,
        });
    }

    /// The bytes vertex buffer slots `start..` may read from their binding offset
    /// (`Ext::VertexBufferSizes`: the D3D12 replay's view sizes; `u32::MAX`: the whole buffer), so
    /// a draw reads 0 past a view's end as past a buffer's. Nothing for a consumer before
    /// [`vmmate_gpucmd::cmd::MINOR_VB_SIZES`] (it bounds reads by the buffer only).
    pub fn set_vertex_buffer_sizes(&mut self, start: usize, sizes: &[u32]) {
        if self.tx.prod.consumer_minor() < vmmate_gpucmd::cmd::MINOR_VB_SIZES {
            return;
        }
        for (slot, &size) in self.vb_sizes.iter_mut().skip(start).zip(sizes) {
            *slot = size;
        }
    }

    /// The depth bounds test of later draws (`Ext::DepthBounds`, the D3D12 replay with
    /// `VMMATE_D3D12_RASTER=1`): (0, 1) turns it off. The caller passes a range the decoder
    /// accepts (`vmmate_d3d12::raster::DepthBounds::wire`). Nothing for a consumer whose
    /// hello lacks `DEPTH_BOUNDS` (its caps answer FALSE, so the replay never calls this).
    pub fn set_depth_bounds(&mut self, min: f32, max: f32) {
        let runs = self
            .gpu_hello()
            .is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::DEPTH_BOUNDS != 0);
        if runs && (0.0..=1.0).contains(&min) && (0.0..=1.0).contains(&max) && min <= max {
            self.depth_bounds = (min, max);
        }
    }

    /// Commands recorded so far (a stamp: anything recorded since moves it).
    pub fn commands_recorded(&self) -> u64 {
        self.tx.commands
    }

    /// What a transfer does before its command, for uploads that must land after earlier
    /// clears in stream order (ClearView's rectangles, docs/designs/d3d11-caps.md §4.2): the
    /// clears pending on the bound targets go out (else the next pass's load action would
    /// clear over the upload), then the pass ends.
    pub fn order_after_clears(&mut self) {
        #[cfg(test)]
        self.test_op(TestOp::Ordered);
        self.flush_clears();
        self.end_pass();
    }

    #[cfg(test)]
    fn test_op(&mut self, op: TestOp) {
        if self.test_ops.len() < 4096 {
            self.test_ops.push(op);
        }
    }

    /// Transfers run outside passes: pending clears go out first (they may target the
    /// resources involved), then the pass ends.
    fn transfer(&mut self, cmd: &Ext<'_>) {
        self.flush_clears();
        self.end_pass();
        self.tx.push(cmd);
    }

    /// Direct3D 12 CopyTextureRegion from a buffer footprint: box `dst_box` of texture
    /// `dst`'s subresource from buffer `src`'s rows at byte `offset` (`pitches`: row and
    /// slice pitch), copied by the GPU in queue order (protocol 1.16): a buffer over the
    /// app's upload memory (`BufferMemory`) is never copied on the CPU. False if the
    /// executor is older or an id is 0 (the caller copies through UpdateSubresource).
    pub fn copy_buffer_to_texture(
        &mut self,
        (dst, dst_subresource, dst_box): (u32, u32, Box3),
        (src, offset): (u32, u64),
        (row_pitch, depth_pitch): (u32, u32),
    ) -> bool {
        if self.tx.prod.consumer_minor() < 16 || dst == 0 || src == 0 {
            return false;
        }
        self.materialize(src);
        self.transfer(&Ext::CopyBufferToTexture {
            dst,
            dst_subresource,
            dst_box,
            src,
            offset,
            row_pitch,
            depth_pitch,
        });
        true
    }

    pub fn copy_resource(&mut self, dst: u32, src: u32) {
        self.materialize(dst);
        self.materialize(src);
        if dst != 0 && src != 0 {
            self.transfer(&Ext::CopyResource { dst, src });
        }
    }

    /// CopySubresourceRegion: `src_box` (None = whole source subresource) to `dst_xyz`.
    /// For buffers the box is a byte range and `dst_xyz[0]` a byte offset.
    pub fn copy_subresource_region(
        &mut self,
        dst: u32,
        dst_subresource: u32,
        dst_xyz: [u32; 3],
        src: u32,
        src_subresource: u32,
        src_box: Option<Box3>,
    ) {
        if dst == 0 || src == 0 {
            return;
        }
        self.materialize(dst);
        self.materialize(src);
        if let Some(b) = src_box
            && (b.left >= b.right || b.top >= b.bottom || b.front >= b.back)
        {
            return; // D3D11: an empty box copies nothing
        }
        self.transfer(&Ext::CopySubresourceRegion {
            dst,
            dst_subresource,
            dst_x: dst_xyz[0],
            dst_y: dst_xyz[1],
            dst_z: dst_xyz[2],
            src,
            src_subresource,
            src_box,
        });
    }

    pub fn resolve_subresource(
        &mut self,
        dst: u32,
        dst_subresource: u32,
        src: u32,
        src_subresource: u32,
        format: u32,
    ) {
        if dst != 0 && src != 0 {
            self.transfer(&Ext::ResolveSubresource {
                dst,
                dst_subresource,
                src,
                src_subresource,
                format,
            });
        }
    }

    /// GenerateMips on a shader resource view.
    pub fn generate_mips(&mut self, view: u32) {
        if view != 0 {
            self.transfer(&Ext::GenerateMips { view });
        }
    }

    // ------------------------------------------------------------ readback (1.1)

    /// Waits (kicking) until the consumer reports fence `value` complete.
    fn wait_fence(&mut self, value: u64) -> bool {
        if self.is_chunk() {
            self.chunk_spoil("a fence wait");
            return false;
        }
        let ok = self.wait_fence_inner(value);
        // RETIRE2: what the wait saw complete is freed now, not at the next submission
        if ok && self.retire2 {
            self.free_retired();
        }
        ok
    }

    fn wait_fence_inner(&mut self, value: u64) -> bool {
        if let Some(ok) = self.tx.wait_async(value) {
            if !ok {
                crate::stats::COUNTS.fence_timeouts.bump();
                eprintln!("vmmate-d3d: fence {value} timed out (GPU not completing fences)");
            }
            return ok;
        }
        if self.tx.prod.completed_fence() >= value {
            return true;
        }
        let timer = crate::bstats::Timer::start();
        let ok = self.wait_fence_sync(value);
        crate::bstats::add(crate::bstats::col::FW, 1);
        timer.stop(self.tx.wait_cause);
        ok
    }

    /// [`Self::wait_fence`] without an asynchronous executor: kicks until the fence completed.
    fn wait_fence_sync(&mut self, value: u64) -> bool {
        for attempt in 0..WAIT_LIMIT {
            if self.tx.prod.completed_fence() >= value {
                return true;
            }
            if self.tx.broken {
                return false;
            }
            self.tx.kick();
            if attempt > 64 {
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
        }
        crate::stats::COUNTS.fence_timeouts.bump();
        eprintln!("vmmate-d3d: readback timed out (GPU not completing fences)");
        false
    }

    /// [`Self::wait_fence`] timed into boundary counter column `cause` (a `col::FW_*_NS`).
    fn wait_fence_for(&mut self, value: u64, cause: usize) -> bool {
        self.tx.wait_cause = cause;
        let ok = self.wait_fence(value);
        self.tx.wait_cause = crate::bstats::col::FW_OTHER_NS;
        ok
    }

    /// One `Readback` of at most one heap chunk: allocates and zero-fills the range, emits
    /// the readback and a fence, submits and waits. Returns the heap offset of the bytes.
    /// The zero fill is what a consumer that skips `Readback` (a 1.0 executor, the
    /// in-process drain) leaves there: such reads return zeros, never stale upload data.
    fn readback_one(
        &mut self,
        resource: u32,
        subresource: u32,
        src_box: Option<Box3>,
        len: usize,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Option<usize> {
        let off = self.heap_alloc(len as u64)? as usize;
        // SAFETY: [off, off + len) is a fresh, producer-owned heap allocation.
        unsafe { std::ptr::write_bytes(self.heap_mem.as_ptr().add(off), 0, len) };
        self.tx.push(&Ext::Readback {
            resource,
            subresource,
            src_box,
            offset: off as u64,
            len: len as u64,
            row_pitch: row_pitch as u32,
            depth_pitch: depth_pitch as u32,
        });
        self.submit_fence_for(crate::bstats::col::SUBMIT_RB);
        let fence = self.fence;
        self.wait_fence_for(fence, crate::bstats::col::FW_RB_NS)
            .then_some(off)
    }

    /// The bytes of a completed readback at heap offset `off`.
    fn heap_bytes(&self, off: usize, len: usize) -> &[u8] {
        // SAFETY: [off, off + len) was allocated by `readback_one`, inside the mapping; the
        // consumer finished writing it before reporting the fence (Acquire load), and no
        // allocation reuses it before the next `heap_alloc`, which needs `&mut self`.
        unsafe { std::slice::from_raw_parts(self.heap_mem.as_ptr().add(off), len) }
    }

    /// Map(READ) of a texture subresource: reads `rg` back from the GPU into `dst`, rows
    /// `dst_pitch` apart and slices `dst_depth_pitch` apart. Ends the pass, submits and
    /// waits for the GPU (several round trips if the subresource exceeds a heap chunk).
    /// Returns false if the stream is broken or the GPU did not complete; rows not read
    /// back are left untouched. Without an executor the bytes read back are zeros.
    pub fn readback(
        &mut self,
        rg: &Region,
        dst: &mut [u8],
        dst_pitch: usize,
        dst_depth_pitch: usize,
    ) -> bool {
        let slice_bytes = rg.row_bytes.saturating_mul(rg.rows);
        let total = slice_bytes.saturating_mul(rg.slices);
        let mut _prof = super::prof::Scope::new(super::prof::Ev::Readback);
        _prof.bytes = total;
        self.materialize(rg.resource);
        if total == 0 || rg.resource == 0 {
            return true;
        }
        let _rb = crate::bstats::Readback::start(crate::bstats::col::RB_MAP).site(
            rg.resource,
            total as u64,
            [
                rg.extent.right.saturating_sub(rg.extent.left),
                rg.extent.bottom.saturating_sub(rg.extent.top),
                rg.extent.back.saturating_sub(rg.extent.front),
            ],
        );
        self.flush_clears();
        self.split_pass();
        let e = rg.extent;
        // Bands: (first slice, slices, first row, rows), each at most one heap chunk.
        let mut bands = Vec::new();
        let chunk = HEAP_CHUNK as usize;
        if total <= chunk {
            bands.push((0, rg.slices, 0, rg.rows));
        } else if slice_bytes <= chunk {
            let group = chunk / slice_bytes;
            bands.extend((0..rg.slices).step_by(group).map(|z| {
                let n = group.min(rg.slices - z);
                (z, n, 0, rg.rows)
            }));
        } else {
            let band = (chunk / rg.row_bytes).max(1);
            for z in 0..rg.slices {
                bands.extend((0..rg.rows).step_by(band).map(|r| {
                    let n = band.min(rg.rows - r);
                    (z, 1, r, n)
                }));
            }
        }
        for (z, nz, r, nr) in bands {
            let whole = z == 0 && nz == rg.slices && r == 0 && nr == rg.rows;
            let src_box = (!whole).then(|| Box3 {
                left: e.left,
                right: e.right,
                top: e.top.saturating_add(r as u32 * rg.block),
                bottom: e
                    .top
                    .saturating_add((r + nr) as u32 * rg.block)
                    .min(e.bottom),
                front: e.front.saturating_add(z as u32),
                back: e.front.saturating_add((z + nz) as u32).min(e.back),
            });
            let band_slice = rg.row_bytes * nr;
            let Some(off) = self.readback_one(
                rg.resource,
                rg.subresource,
                src_box,
                band_slice * nz,
                rg.row_bytes,
                band_slice,
            ) else {
                return false;
            };
            let bytes = self.heap_bytes(off, band_slice * nz);
            for dz in 0..nz {
                for dr in 0..nr {
                    let s = dz * band_slice + dr * rg.row_bytes;
                    let d = (z + dz) * dst_depth_pitch + (r + dr) * dst_pitch;
                    if let (Some(out), Some(src)) = (
                        dst.get_mut(d..d + rg.row_bytes),
                        bytes.get(s..s + rg.row_bytes),
                    ) {
                        out.copy_from_slice(src);
                    }
                }
            }
        }
        true
    }

    /// Whether the executor takes protocol 1.5 `ReadbackMemory` (readbacks issued ahead).
    pub fn supports_readback_memory(&self) -> bool {
        self.tx.prod.consumer_minor() >= 5
    }

    /// F3: Map(READ) of `rg` into `mem` (protocol 1.5 `ReadbackMemory`, tightly packed as in
    /// [`Recorder::readback_ahead`]), submitted at once. Returns the ticket to wait on once
    /// the lock is released; once it completed, `mem` holds the bytes (if it times out, hand
    /// `mem` to [`Recorder::retire_memory`]: the GPU may still write it). None: read back
    /// under the lock instead: Err(false) when nothing was recorded (no unlocked waits, an older
    /// executor, `mem` too small), Err(true) when the copy was recorded but no ticket can be had
    /// (retire `mem`).
    pub fn readback_ticket(
        &mut self,
        rg: &Region,
        buffer: bool,
        mem: &Mapping,
    ) -> Result<FenceTicket, bool> {
        if !self.unlocked_ok() {
            return Err(false);
        }
        let fence = self.readback_memory(rg, buffer, mem, true).ok_or(false)?;
        if buffer {
            self.buffer_readbacks += 1;
        }
        // Err(true): the readback was recorded (the stream broke meanwhile), so `mem` may
        // still be written: the caller retires it
        self.fence_ticket(fence, crate::bstats::col::FW_RB_NS)
            .ok_or(true)
    }

    /// Issues a readback of `rg` (`resource` 0: nothing) into `mem` without waiting
    /// (protocol 1.5 `ReadbackMemory`, tightly packed: rows `rg.row_bytes` apart, slices
    /// `row_bytes * rows` apart; for a buffer `rg.row_bytes` bytes from byte 0). Returns
    /// the fence after which the bytes are in `mem` ([`Recorder::wait_completed`]); `mem`
    /// must stay alive and untouched until then (hand it to [`Recorder::retire_memory`]
    /// to drop it early). `None` if `mem` is too small or the executor is older.
    pub fn readback_ahead(&mut self, rg: &Region, buffer: bool, mem: &Mapping) -> Option<u64> {
        self.readback_memory(rg, buffer, mem, false)
    }

    /// [`Recorder::readback_ahead`]; `rounded` (F3's own readbacks, whose kept memory may be
    /// larger than one Map needs): the command names only the request rounded up to the
    /// protocol's alignment, not the whole mapping. RB1's read-ahead sends the mapping as on
    /// main (its memory is sized to the request).
    fn readback_memory(
        &mut self,
        rg: &Region,
        buffer: bool,
        mem: &Mapping,
        rounded: bool,
    ) -> Option<u64> {
        self.materialize(rg.resource);
        let len = rg.row_bytes.checked_mul(rg.rows)?.checked_mul(rg.slices)?;
        if !self.supports_readback_memory() || len == 0 || len > mem.len() || rg.resource == 0 {
            return None;
        }
        let src_box = buffer.then_some(Box3 {
            left: 0,
            right: u32::try_from(rg.row_bytes).ok()?,
            top: 0,
            bottom: 1,
            front: 0,
            back: 1,
        });
        self.transfer(&Ext::ReadbackMemory {
            resource: rg.resource,
            subresource: rg.subresource,
            src_box,
            addr: mem.as_ptr() as u64,
            len: if rounded {
                (len as u64)
                    .next_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN)
                    .min(mem.len() as u64)
            } else {
                mem.len() as u64
            },
            row_pitch: rg.row_bytes as u32,
            depth_pitch: (rg.row_bytes * rg.rows) as u32,
        });
        let fence = self.work_fence();
        if self.readback2 && !self.is_chunk() {
            self.readback_due = fence;
        }
        Some(fence)
    }

    /// RB1 (`VMMATE_D3D11_READBACK2=1`): submits the readback issued ahead last, if it is not
    /// submitted yet, before the GPU work about to be recorded joins its submission (see
    /// [`crate::readback2`]). Called with no pass open; pending clears stay pending (recorded
    /// after the copy, they belong to the next submission).
    fn submit_readback_due(&mut self) {
        let due = std::mem::take(&mut self.readback_due);
        if !crate::readback2::submit_due(due, self.fence, self.readback_flushes_frame) {
            return;
        }
        self.end_pass();
        self.submit_fence_for(crate::bstats::col::SUBMIT_RB);
        self.readback_flushes_frame += 1;
        self.readback_flushes += 1;
        super::prof::done(super::prof::Ev::Rb2Flush, super::prof::start(), 0);
    }

    /// Early readback submissions so far (`VMMATE_D3D11_READBACK2=1`).
    pub fn readback_flushes(&self) -> u64 {
        self.readback_flushes
    }

    /// Count of recorded commands that may write buffers behind the CPU's back (UAV and
    /// stream-output writes): unchanged since a buffer's last readback means its CPU
    /// shadow still holds what the GPU has, as far as those are concerned.
    pub fn uav_writes(&self) -> u64 {
        self.uav_writes
    }

    /// Direct3D 12 texture -> readback buffer copy: `rg` of texture `resource` written by the
    /// GPU at `addr` (`len` bytes of page-aligned producer memory the caller keeps until the
    /// work recorded so far has completed) with the footprint's row and slice pitches. No
    /// wait. False if the executor is older (the caller reads back itself).
    pub fn readback_texture_into(
        &mut self,
        resource: u32,
        subresource: u32,
        rg: Box3,
        (addr, len): (u64, u64),
        (row_pitch, depth_pitch): (u32, u32),
    ) -> bool {
        if !self.supports_readback_memory() || resource == 0 {
            return false;
        }
        self.transfer(&Ext::ReadbackMemory {
            resource,
            subresource,
            src_box: Some(rg),
            addr,
            len,
            row_pitch,
            depth_pitch,
        });
        true
    }

    /// Whether fence `value` has completed, after making sure it was submitted (a Map
    /// with DO_NOT_WAIT: the GPU starts on it, nobody waits).
    pub fn poll_completed(&mut self, value: u64) -> bool {
        self.submit_through(value);
        self.completed_fence() >= value
    }

    /// Map(READ) of a buffer: its first `dst.len()` bytes into `dst` (byte ranges of at
    /// most one heap chunk each). As [`readback`](Self::readback).
    pub fn readback_buffer(&mut self, buffer: u32, dst: &mut [u8]) -> bool {
        self.materialize(buffer);
        let mut _prof = super::prof::Scope::new(super::prof::Ev::Readback);
        _prof.bytes = dst.len();
        if dst.is_empty() || buffer == 0 {
            return true;
        }
        let _rb = crate::bstats::Readback::start(crate::bstats::col::RB_BUF).site(
            buffer,
            dst.len() as u64,
            [dst.len() as u32, 1, 1],
        );
        self.buffer_readbacks += 1;
        self.flush_clears();
        self.split_pass();
        let whole = dst.len() as u64 <= HEAP_CHUNK;
        for (i, chunk) in dst.chunks_mut(HEAP_CHUNK as usize).enumerate() {
            let left = (i as u64 * HEAP_CHUNK) as u32;
            let src_box = (!whole).then(|| Box3 {
                left,
                right: left.saturating_add(chunk.len() as u32),
                top: 0,
                bottom: 1,
                front: 0,
                back: 1,
            });
            let n = chunk.len();
            let Some(off) = self.readback_one(buffer, 0, src_box, n, n, n) else {
                return false;
            };
            chunk.copy_from_slice(self.heap_bytes(off, n));
        }
        true
    }

    /// The `dst.len()` bytes at byte `offset` of `buffer`, read back and waited for (indirect
    /// draw arguments: no staging resource, no read-ahead entry). At most one heap chunk.
    /// False: the range wraps or is over a chunk, or the readback failed.
    pub fn readback_buffer_at(&mut self, buffer: u32, offset: u32, dst: &mut [u8]) -> bool {
        if self.is_chunk() {
            self.chunk_spoil("an indirect call's argument readback");
            return false;
        }
        self.materialize(buffer);
        if dst.is_empty() || buffer == 0 {
            return true;
        }
        let n = dst.len();
        let Some(right) = u32::try_from(n)
            .ok()
            .filter(|&n| u64::from(n) <= HEAP_CHUNK)
            .and_then(|n| offset.checked_add(n))
        else {
            return false;
        };
        let _rb = crate::bstats::Readback::start(crate::bstats::col::RB_IND).site(
            buffer,
            n as u64,
            [offset, n as u32, 1],
        );
        let mut _prof = super::prof::Scope::new(super::prof::Ev::Readback);
        _prof.bytes = n;
        self.buffer_readbacks += 1;
        self.flush_clears();
        self.end_pass();
        let src_box = Box3 {
            left: offset,
            right,
            top: 0,
            bottom: 1,
            front: 0,
            back: 1,
        };
        let Some(off) = self.readback_one(buffer, 0, Some(src_box), n, n, n) else {
            return false;
        };
        dst.copy_from_slice(self.heap_bytes(off, n));
        true
    }

    // ------------------------------------------------------------ state (lazy)

    pub fn set_input_layout(&mut self, id: u32) {
        self.b.pso.input_layout = id;
    }
    pub fn set_topology(&mut self, topology: u32) {
        self.b.pso.topology = topology;
    }
    pub fn set_shader(&mut self, stage: ShaderStage, id: u32) {
        match stage {
            ShaderStage::Vertex => self.b.pso.vs = id,
            ShaderStage::Pixel => self.b.pso.ps = id,
            ShaderStage::Geometry => self.b.gs = id,
            ShaderStage::Hull => self.b.tess.0 = id,
            ShaderStage::Domain => self.b.tess.1 = id,
            ShaderStage::Compute => self.b.cs.shader = id,
            // a mesh shader is bound as the vertex shader, an amplification shader goes with
            // each DispatchMesh (Ext::DispatchMesh)
            ShaderStage::Amplification | ShaderStage::Mesh => {}
        }
    }
    pub fn set_blend_state(&mut self, id: u32, factor: [f32; 4], sample_mask: u32) {
        self.b.pso.blend = id;
        self.b.pso.sample_mask = sample_mask;
        self.b.dynamic.blend_factor = factor;
    }
    pub fn set_depth_stencil_state(&mut self, id: u32, stencil_ref: u32) {
        self.b.pso.depth_stencil = id;
        self.b.dynamic.stencil_ref = stencil_ref;
    }
    pub fn set_rasterizer_state(&mut self, id: u32) {
        self.b.pso.rasterizer = id;
    }
    pub fn set_vertex_buffers(&mut self, start: u32, buffers: &[VertexBuffer]) {
        let start = start as usize;
        for (i, b) in buffers.iter().enumerate() {
            if let Some(slot) = self.b.vbs.get_mut(start + i) {
                *slot = *b;
            }
        }
        self.dirty_vbs
            .add(start.min(VBS), start.saturating_add(buffers.len()).min(VBS));
    }
    pub fn set_index_buffer(&mut self, buffer: u32, format: u32, offset: u32) {
        self.b.ib = (buffer, format, offset);
    }
    /// Whole-buffer constant buffer bindings (`0` = unbind).
    pub fn set_constant_buffers(&mut self, stage: ShaderStage, start: u32, buffers: &[u32]) {
        self.set_constant_buffer_ranges(stage, start, buffers, None);
    }
    /// D3D11.1 ranged bindings (`*SetConstantBuffers1`): `ranges` holds, per buffer, the
    /// first constant and the number of constants (16 bytes each); `None` (both arrays
    /// null in the API) binds whole buffers. Ranges past the buffer's end are legal in
    /// D3D11.1 (the shader reads zeros there); the executor pads.
    pub fn set_constant_buffer_ranges(
        &mut self,
        stage: ShaderStage,
        start: u32,
        buffers: &[u32],
        ranges: Option<(&[u32], &[u32])>,
    ) {
        self.cb_changed();
        if self.is_chunk() {
            for &b in buffers {
                self.chunk_pull_inline(b);
            }
        }
        if let Some(s) = stage_index(stage) {
            let end = (start as usize).saturating_add(buffers.len()).min(CBS);
            for slot in (start as usize).min(end)..end {
                self.b.cb_bytes[s][slot].clear();
                self.b.cb_bytes_dirty[s][slot] = false;
                self.dirty_cbs[s] |= 1 << slot;
            }
        }
        let table = match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &mut self.b.cs.cbs,
            (_, Some(s)) => &mut self.b.cbs[s],
            _ => return,
        };
        for (i, &b) in buffers.iter().enumerate() {
            let (first, num) = ranges.map_or((0, 0), |(f, n)| {
                (
                    f.get(i).copied().unwrap_or(0),
                    n.get(i).copied().unwrap_or(0),
                )
            });
            if let Some(slot) = table.get_mut(start as usize + i) {
                *slot = Cb {
                    buffer: b,
                    offset: if b == 0 { 0 } else { first.saturating_mul(16) },
                    size: if b == 0 { 0 } else { num.saturating_mul(16) },
                };
            }
        }
    }
    /// Inline constants for `slot` of a vertex or pixel stage (at most
    /// `limits::INLINE_CONSTANTS` bytes; empty = unbind): sent in the stream before the
    /// next draw (Metal `set*Bytes`, no buffer object), and again in every later pass
    /// until changed. Replaces a buffer bound to the slot. Direct3D 9's constant
    /// registers, which apps change between most draws, travel this way.
    pub fn set_constant_bytes(&mut self, stage: ShaderStage, slot: u32, bytes: &[u8]) {
        self.set_constant_bytes_with(stage, slot, |v| v.extend_from_slice(bytes));
    }
    /// [`Recorder::set_constant_bytes`] with the bytes written in place by `fill` into an empty
    /// buffer the recorder keeps, so the caller builds them without a copy of its own and,
    /// once warm, without an allocation (G06, FUNDAMENTALS-GRAPHICS F22). Bytes past
    /// `limits::INLINE_CONSTANTS` are dropped; equal bytes change nothing.
    pub fn set_constant_bytes_with(
        &mut self,
        stage: ShaderStage,
        slot: u32,
        fill: impl FnOnce(&mut Vec<u8>),
    ) {
        self.cb_changed();
        let (Some(s), true) = (stage_index(stage), slot < CBS as u32) else {
            return;
        };
        let slot = slot as usize;
        let mut bytes = std::mem::take(&mut self.cb_scratch);
        bytes.clear();
        fill(&mut bytes);
        bytes.truncate(limits::INLINE_CONSTANTS as usize);
        if self.b.cb_bytes[s][slot] == bytes && !bytes.is_empty() {
            self.cb_scratch = bytes;
            return;
        }
        self.b.cbs[s][slot] = Cb::default();
        self.dirty_cbs[s] |= 1 << slot;
        self.b.cb_bytes_dirty[s][slot] = !bytes.is_empty();
        self.cb_scratch = std::mem::replace(&mut self.b.cb_bytes[s][slot], bytes);
    }
    pub fn set_shader_resources(&mut self, stage: ShaderStage, start: u32, views: &[u32]) {
        if let Some(s) = stage_index(stage) {
            let lo = (start as usize).min(SRVS);
            self.dirty_srvs[s].add(lo, lo.saturating_add(views.len()).min(SRVS));
        }
        let table = match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &mut self.b.cs.srvs,
            (_, Some(s)) => &mut self.b.srvs[s],
            _ => return,
        };
        for (i, &v) in views.iter().enumerate() {
            if let Some(slot) = table.get_mut(start as usize + i) {
                *slot = v;
            }
        }
    }
    pub fn set_samplers(&mut self, stage: ShaderStage, start: u32, samplers: &[u32]) {
        if let Some(s) = stage_index(stage) {
            let lo = (start as usize).min(SAMPLERS);
            self.dirty_samplers[s].add(lo, lo.saturating_add(samplers.len()).min(SAMPLERS));
        }
        let table = match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &mut self.b.cs.samplers,
            (_, Some(s)) => &mut self.b.samplers[s],
            _ => return,
        };
        for (i, &v) in samplers.iter().enumerate() {
            if let Some(slot) = table.get_mut(start as usize + i) {
                *slot = v;
            }
        }
    }
    /// CSSetUnorderedAccessViews (`stage` Compute: slots `start..` change) and the UAV
    /// half of OMSetRenderTargetsAndUnorderedAccessViews (`stage` Pixel: the caller passes
    /// the whole table, D3D11 replaces it). `counts` (the append/consume initial counts,
    /// `u32::MAX` = keep) go out at once, with the binding: D3D11 sets the hidden counter
    /// at bind time.
    pub fn set_uavs(
        &mut self,
        stage: ShaderStage,
        start: u32,
        views: &[u32],
        counts: Option<&[u32]>,
    ) {
        let table = match stage {
            ShaderStage::Compute => &mut self.b.cs.uavs,
            ShaderStage::Pixel => &mut self.b.ps_uavs,
            _ => return,
        };
        // a consumer before 1.14 binds 16 slots, one before 1.13 8: the rest stay unbound
        // (never sent)
        let limit = match self.tx.prod.consumer_minor() {
            14.. => UAVS,
            13 => limits::REGISTER_UAVS as usize,
            _ => limits::UAVS_1_12 as usize,
        };
        let start = (start as usize).min(limit);
        let views = &views[..views.len().min(limit - start)];
        table[start..start + views.len()].copy_from_slice(views);
        if stage == ShaderStage::Pixel {
            self.dirty_ps_uavs.add(start, start + views.len());
            self.b.ps_uav_any = self.b.ps_uavs.iter().any(|&v| v != 0);
        } else {
            self.cs_a8_uavs = self.a8_cs_mask();
        }
        let counts = counts.map(|c| &c[..c.len().min(views.len())]);
        if let Some(c) =
            counts.filter(|c| c.len() == views.len() && c.iter().any(|&v| v != u32::MAX))
        {
            self.tx.push(&Ext::SetUnorderedAccessViews {
                stage,
                start_slot: start as u32,
                views: List::Slice(views),
                counts: List::Slice(c),
            });
            // what the consumer now has bound (compute; pixel bindings persist under PersistPass)
            if stage == ShaderStage::Compute {
                self.sent_cs.uavs[start..start + views.len()].copy_from_slice(views);
            } else if self.in_pass || self.persist_sent {
                self.sent_ps_uavs[start..start + views.len()].copy_from_slice(views);
            }
        }
    }
    pub fn set_viewports(&mut self, viewports: &[Viewport]) {
        let v = &viewports[..viewports.len().min(limits::VIEWPORTS as usize)];
        if self.b.viewports != v {
            self.b.viewports.clear();
            self.b.viewports.extend_from_slice(v);
            self.viewports_dirty = true;
        }
    }
    pub fn set_scissors(&mut self, rects: &[Rect]) {
        let r = &rects[..rects.len().min(limits::VIEWPORTS as usize)];
        if self.b.scissors != r {
            self.b.scissors.clear();
            self.b.scissors.extend_from_slice(r);
            self.scissors_dirty = true;
        }
    }

    /// OMSetRenderTargets. A change of targets ends the open pass (after emitting any
    /// clears still pending on the old targets).
    pub fn set_render_targets(&mut self, rtvs: &[Target], dsv: Option<Target>) {
        let n = rtvs.len().min(RTS);
        let dsv = dsv.unwrap_or_default();
        if n == self.n_targets && self.targets[..n] == rtvs[..n] && dsv == self.depth {
            return;
        }
        self.flush_clears();
        self.end_pass();
        self.targets = [Target::default(); RTS];
        self.targets[..n].copy_from_slice(&rtvs[..n]);
        self.n_targets = n;
        self.depth = dsv;
        self.target_formats();
    }

    /// The pipeline state's attachment formats and sample count, from the bound targets.
    fn target_formats(&mut self) {
        let dsv = self.depth;
        for (f, t) in self.b.pso.rt_formats.iter_mut().zip(&self.targets) {
            *f = if t.view != 0 { t.format } else { 0 };
        }
        self.b.pso.depth_format = if dsv.view != 0 { dsv.format } else { 0 };
        self.b.pso.sample_count = self
            .targets
            .iter()
            .chain(std::iter::once(&dsv))
            .find(|t| t.view != 0)
            .map_or(1, |t| t.samples.max(1));
    }

    /// ClearState: everything unbound, default state.
    pub fn clear_state(&mut self) {
        self.cb_changed();
        self.set_render_targets(&[], None);
        self.b.pso = default_pso();
        self.b.gs = 0;
        self.b.tess = (0, 0);
        self.b.dynamic = default_dynamic();
        self.b.vbs = [VertexBuffer::default(); VBS];
        self.b.ib = (0, 0, 0);
        self.b.cbs = [[Cb::default(); CBS]; STAGES];
        self.b.srvs = [[0; SRVS]; STAGES];
        self.b.samplers = [[0; SAMPLERS]; STAGES];
        self.b.ps_uavs = [0; UAVS];
        self.b.ps_uav_any = false;
        self.b.cb_bytes = Default::default();
        self.b.cb_bytes_dirty = [[false; CBS]; STAGES];
        self.mark_all_bindings();
        self.b.cs = Compute::EMPTY;
        self.cs_a8_uavs = 0;
        self.b.unexecuted = 0;
        if self.so_bound {
            self.set_so_targets([0; 4], [0; 4], [0; 4]);
        }
        self.set_viewports(&[]);
        self.set_scissors(&[]);
        if self.persist_sent {
            self.end_pass();
            self.tx.push(&Ext::PersistPass { persist: true });
            self.reset_sent_shadows();
        }
    }

    /// SwapDeviceContextState: makes `s` the current state and leaves the current one in
    /// `s`, by exchange: the binding block moves by pointer, nothing is copied slot by slot.
    /// The render targets go through [`Self::set_render_targets`] (the open pass ends only
    /// if they differ). What must be sent again is found by comparing the two blocks: each
    /// table's dirty window grows by the range where they differ (outside a window the
    /// current state is what the consumer has, so it still is), and the next draw sends
    /// only those slots: Direct2D's swap in and back out costs no commands when its state
    /// and the app's agree. Stream-output targets come back in append mode (their filled
    /// sizes are kept, as D3D11 keeps them across a swap).
    pub fn exchange_state(&mut self, s: &mut SavedState) {
        self.cb_changed();
        let (targets, n, depth) = (s.targets, s.n_targets, s.depth);
        (s.targets, s.n_targets, s.depth) = (self.targets, self.n_targets, self.depth);
        self.set_render_targets(&targets[..n.min(RTS)], Some(depth));
        std::mem::swap(&mut self.b, &mut s.b);
        self.cs_a8_uavs = self.a8_cs_mask();
        // `set_render_targets` wrote the formats into the block that left
        self.target_formats();
        let (new, old) = (&*self.b, &*s.b);
        let (lo, hi) = diff_eq(&new.vbs, &old.vbs);
        self.dirty_vbs.add(lo, hi);
        for st in 0..STAGES {
            let (lo, hi) = diff_eq(&new.srvs[st], &old.srvs[st]);
            self.dirty_srvs[st].add(lo, hi);
            let (lo, hi) = diff_eq(&new.samplers[st], &old.samplers[st]);
            self.dirty_samplers[st].add(lo, hi);
            let inline = new.cb_bytes[st]
                .iter()
                .chain(&old.cb_bytes[st])
                .any(|b| !b.is_empty());
            if !inline && new.cbs[st] == old.cbs[st] {
                continue;
            }
            for slot in 0..CBS {
                let bytes_differ = inline && new.cb_bytes[st][slot] != old.cb_bytes[st][slot];
                if new.cbs[st][slot] != old.cbs[st][slot] || bytes_differ {
                    self.dirty_cbs[st] |= 1 << slot;
                }
            }
        }
        // inline bytes: pending where the outgoing block had them pending, or where the
        // incoming bytes differ from what the slot had
        for st in 0..STAGES {
            for slot in 0..CBS {
                let (nb, ob) = (&self.b.cb_bytes[st][slot], &s.b.cb_bytes[st][slot]);
                self.b.cb_bytes_dirty[st][slot] = if nb.len() == ob.len() && nb == ob {
                    s.b.cb_bytes_dirty[st][slot]
                } else {
                    !nb.is_empty()
                };
            }
        }
        let (lo, hi) = diff_eq(&self.b.ps_uavs, &s.b.ps_uavs);
        self.dirty_ps_uavs.add(lo, hi);
        if self.b.viewports != s.b.viewports {
            self.viewports_dirty = true;
        }
        if self.b.scissors != s.b.scissors {
            self.scissors_dirty = true;
        }
        let (so, so_bound) = (s.so_targets, s.so_bound);
        (s.so_targets, s.so_bound) = (self.so_targets, self.so_bound);
        if (so_bound || self.so_bound) && self.executes_stream_output() {
            self.set_so_targets(so.map(|t| t.0), [u32::MAX; 4], so.map(|t| t.1));
        } else {
            (self.so_targets, self.so_bound) = (so, so_bound);
        }
    }

    /// Whether the consumer executes stream output (protocol 1.7).
    /// Stream-output statistics so far, (primitives written, primitives needed): this
    /// side's count (consumers before 1.8: fixed-output draws only) plus the GPU's, read back (a
    /// wait for the GPU) only when such a draw happened since the last read.
    pub fn so_totals(&mut self) -> (u64, u64) {
        if self.so_gpu_dirty && self.tx.prod.consumer_minor() >= 8 {
            self.so_gpu_dirty = false;
            if let Some(off) = self.heap_alloc(8) {
                let off = off as usize;
                // SAFETY: [off, off + 8) is a fresh, producer-owned heap allocation.
                unsafe { std::ptr::write_bytes(self.heap_mem.as_ptr().add(off), 0, 8) };
                self.tx
                    .push(&Ext::ReadStreamOutputStatistics { offset: off as u64 });
                self.submit_fence_for(crate::bstats::col::SUBMIT_RB);
                let fence = self.fence;
                if self.wait_fence_for(fence, crate::bstats::col::FW_RB_NS) {
                    let b = self.heap_bytes(off, 8);
                    let needed = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    let written = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                    let (lw, ln) = self.so_gpu_words;
                    self.so_gpu.0 += u64::from(written.wrapping_sub(lw));
                    self.so_gpu.1 += u64::from(needed.wrapping_sub(ln));
                    self.so_gpu_words = (written, needed);
                }
            }
        }
        (
            self.so_written + self.so_gpu.0,
            self.so_needed + self.so_gpu.1,
        )
    }

    pub fn executes_stream_output(&self) -> bool {
        self.tx.prod.consumer_minor() >= 7
    }

    /// CreateGeometryShaderWithStreamOutput: object streaming `shader`'s output (a
    /// geometry or vertex shader object id) as `entries` lay it out (protocol 1.7).
    pub fn create_stream_output(
        &mut self,
        shader: u32,
        rasterize: bool,
        strides: [u32; 4],
        entries: &[vmmate_gpucmd::cmd::SoDecl],
        info: SoInfo,
    ) -> u32 {
        let id = self.alloc_id();
        self.so_infos.insert(id, info);
        if let Some(m) = self.stage_shapes.as_mut() {
            let gs = m.get(&shader).and_then(|s| s.gs);
            m.insert(
                id,
                crate::pipestats::StageShape {
                    gs,
                    threads: 0,
                    rasterize,
                },
            );
        }
        self.tx.push(&Ext::CreateStreamOutput {
            id,
            shader,
            rasterize,
            strides,
            entries: List::Slice(entries),
        });
        id
    }

    /// Stream-output statistics of a draw of `count` vertices (or indices) and
    /// `instances`, with the executor's arithmetic (vmmate-gpu `prepare_so`): a fixed
    /// output per geometry shader invocation fills the targets up to the first primitive
    /// that does not fit in all of them (a declared slot without a buffer counts as full:
    /// nothing is written); an output that varies is only known on the GPU (counted there,
    /// read by [`Recorder::so_totals`]; the targets' filled sizes become unknown).
    fn so_account(&mut self, count: u32, instances: u32) {
        let Some(info) = self.so_infos.get(&self.b.gs).copied() else {
            return;
        };
        // protocol 1.8: the GPU counts every stream-output draw (fixed output too), so the
        // counts never depend on this side repeating the executor's placement (whose filled
        // sizes it may not know: `Executor::so_starts` reads them back, this side cannot)
        if self.tx.prod.consumer_minor() >= 8 {
            self.so_gpu_dirty = true;
            return;
        }
        let Some(topo) = vmmate_dxbc::msl::gs::InputTopology::from_d3d(self.b.pso.topology) else {
            return;
        };
        let vpp = u64::from(if info.vpp != 0 {
            info.vpp
        } else {
            match topo {
                vmmate_dxbc::msl::gs::InputTopology::PointList => 1,
                vmmate_dxbc::msl::gs::InputTopology::LineList
                | vmmate_dxbc::msl::gs::InputTopology::LineStrip => 2,
                _ => 3,
            }
        });
        let bound = |b: usize| -> Option<(u32, u64)> {
            (info.used & (1 << b) != 0 && self.so_targets[b].0 != 0).then_some(self.so_targets[b])
        };
        let known = (0..4).all(|b| {
            bound(b).is_none_or(|(id, _)| {
                self.so_filled
                    .get(&id)
                    .copied()
                    .unwrap_or(Some(0))
                    .is_some()
            })
        });
        let all_bound = (0..4).all(|b| info.used & (1 << b) == 0 || self.so_targets[b].0 != 0);
        match info.fixed.filter(|_| known) {
            Some(fixed) => {
                let total = u64::from(topo.primitives(count))
                    * u64::from(instances)
                    * u64::from(info.instances)
                    * u64::from(fixed);
                let mut limit = if all_bound { total } else { 0 };
                let mut any = false;
                for b in 0..4 {
                    if let Some((id, size)) = bound(b) {
                        any = true;
                        let filled = self.so_filled.get(&id).copied().flatten().unwrap_or(0);
                        let per = u64::from(info.strides[b]) * vpp;
                        if let Some(cap) = size.saturating_sub(filled).checked_div(per) {
                            limit = limit.min(cap);
                        }
                    }
                }
                for b in 0..4 {
                    if let Some((id, _)) = bound(b) {
                        let filled = self.so_filled.get(&id).copied().flatten().unwrap_or(0);
                        let per = u64::from(info.strides[b]) * vpp;
                        self.so_filled.insert(id, Some(filled + limit * per));
                    }
                }
                self.so_needed += total;
                if any {
                    self.so_written += limit;
                }
            }
            None => {
                for b in 0..4 {
                    if let Some((id, _)) = bound(b) {
                        self.so_filled.insert(id, None);
                    }
                }
                self.so_gpu_dirty = true;
            }
        }
    }

    /// DrawAuto (protocol 1.7; skipped with an older consumer).
    pub fn draw_auto(&mut self) {
        if self.b.unexecuted != 0 || !self.executes_stream_output() {
            self.skipped_draws += 1;
            return;
        }
        if self.draw_blend().is_none() {
            self.a8_refused_draws += 1;
            return;
        }
        self.sync(false);
        self.tx.push(&Ext::DrawAuto);
        // a DrawAuto through a stream-output geometry stage streams too: the GPU counts it
        if self.so_infos.contains_key(&self.b.gs) {
            self.so_gpu_dirty = true;
        }
    }

    /// SOSetTargets: buffer ids (0 = none), offsets (`u32::MAX`: append). Not pass state:
    /// sent in order with the draws.
    pub fn set_so_targets(&mut self, buffers: [u32; 4], offsets: [u32; 4], sizes: [u64; 4]) {
        if !self.executes_stream_output() {
            return;
        }
        self.so_bound = buffers.iter().any(|&b| b != 0);
        for i in 0..4 {
            self.so_targets[i] = (buffers[i], sizes[i]);
            if buffers[i] != 0 && offsets[i] != u32::MAX {
                self.so_filled
                    .insert(buffers[i], Some(u64::from(offsets[i]).min(sizes[i])));
            }
        }
        self.tx
            .push(&Ext::SetStreamOutputTargets { buffers, offsets });
    }

    /// Whether the consumer runs D3D12 stream output (`vmmate_gpucmd::cmd::MINOR_SO12`).
    pub fn executes_so12(&self) -> bool {
        self.tx.prod.consumer_minor() >= vmmate_gpucmd::cmd::MINOR_SO12
    }

    /// Whether the consumer's D3D12 stream output streams draws whose scissor is empty and places
    /// a DXIL geometry shader's fixed output in order (executor fixes; the
    /// first executor carrying them is protocol 1.36). An older one streams nothing
    /// for D3D12's default (empty) scissor.
    pub fn streams_so12_in_order(&self) -> bool {
        self.tx.prod.consumer_minor() >= 36
    }

    /// D3D12 SOSetTargets: per slot (buffer, offset, size, filled-size buffer, its offset), the
    /// buffer 0 for none (`Ext::SetStreamOutputTargets12`). False: not sent (an older consumer).
    pub fn so_targets12(&mut self, targets: [(u32, u64, u32, u32, u64); 4]) -> bool {
        if !self.executes_so12() {
            return false;
        }
        for &(b, _, _, f, _) in &targets {
            self.materialize(b);
            self.materialize(f);
        }
        self.so12_bound = targets.iter().any(|t| t.0 != 0);
        self.tx.push(&Ext::SetStreamOutputTargets12 {
            buffers: targets.map(|t| t.0),
            offsets: targets.map(|t| t.1),
            sizes: targets.map(|t| t.2),
            filled: targets.map(|t| t.3),
            filled_offsets: targets.map(|t| t.4),
        });
        true
    }

    /// D3D12 BeginQuery / EndQuery of an SO statistics query: the GPU's statistics words to
    /// `offset` of `buffer` in queue order (`Ext::StreamOutputQuery`).
    pub fn so_query(&mut self, buffer: u32, offset: u64) -> bool {
        if !self.executes_so12() || buffer == 0 {
            return false;
        }
        self.materialize(buffer);
        self.tx.push(&Ext::StreamOutputQuery { buffer, offset });
        true
    }

    /// D3D12 ResolveQueryData of `count` SO statistics queries on the GPU
    /// (`Ext::ResolveStreamOutputQueries`).
    pub fn resolve_so_queries(
        &mut self,
        (src, src_offset): (u32, u64),
        count: u32,
        (dst, dst_offset): (u32, u64),
        zero: bool,
    ) -> bool {
        if !self.executes_so12() || src == 0 || dst == 0 || count == 0 {
            return false;
        }
        self.materialize(src);
        self.materialize(dst);
        self.tx.push(&Ext::ResolveStreamOutputQueries {
            src,
            src_offset,
            count,
            dst,
            dst_offset,
            zero,
        });
        true
    }

    // ------------------------------------------------------------ state queries (Get*)
    //
    // The values the app last set (what D3D11's *Get* calls return; the COM layer pairs
    // them with the object references it holds).

    pub fn input_layout(&self) -> u32 {
        self.b.pso.input_layout
    }
    pub fn topology(&self) -> u32 {
        self.b.pso.topology
    }
    /// Vertex buffer slots 0..16 (buffer id, stride, offset).
    pub fn vertex_buffers(&self) -> &[VertexBuffer] {
        &self.b.vbs
    }
    /// (buffer id, DXGI format, offset).
    pub fn index_buffer(&self) -> (u32, u32, u32) {
        self.b.ib
    }
    /// The shader id bound to `stage` (0: none, or one the executor does not run).
    pub fn shader(&self, stage: ShaderStage) -> u32 {
        match stage {
            ShaderStage::Vertex => self.b.pso.vs,
            ShaderStage::Pixel => self.b.pso.ps,
            ShaderStage::Geometry => self.b.gs,
            ShaderStage::Hull => self.b.tess.0,
            ShaderStage::Domain => self.b.tess.1,
            ShaderStage::Compute => self.b.cs.shader,
            ShaderStage::Amplification | ShaderStage::Mesh => 0,
        }
    }
    /// UAV ids of the pixel (OMSetRenderTargetsAndUnorderedAccessViews) or compute stage.
    pub fn uavs(&self, stage: ShaderStage) -> &[u32] {
        match stage {
            ShaderStage::Pixel => &self.b.ps_uavs,
            ShaderStage::Compute => &self.b.cs.uavs,
            _ => &[],
        }
    }
    fn cb_table(&self, stage: ShaderStage) -> &[Cb] {
        match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &self.b.cs.cbs,
            (_, Some(s)) => &self.b.cbs[s],
            _ => &[],
        }
    }
    /// Constant buffer ids of a VS/PS/CS stage (empty for other stages).
    pub fn constant_buffers(&self, stage: ShaderStage) -> Vec<u32> {
        self.cb_table(stage).iter().map(|c| c.buffer).collect()
    }
    /// Bound byte range (offset, size; size 0 = whole buffer) of each constant buffer
    /// slot of a VS/PS/CS stage (empty for other stages).
    pub fn constant_buffer_ranges(&self, stage: ShaderStage) -> Vec<(u32, u32)> {
        self.cb_table(stage)
            .iter()
            .map(|c| (c.offset, c.size))
            .collect()
    }
    pub fn shader_resources(&self, stage: ShaderStage) -> &[u32] {
        match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &self.b.cs.srvs,
            (_, Some(s)) => &self.b.srvs[s],
            _ => &[],
        }
    }
    pub fn samplers(&self, stage: ShaderStage) -> &[u32] {
        match (stage, stage_index(stage)) {
            (ShaderStage::Compute, _) => &self.b.cs.samplers,
            (_, Some(s)) => &self.b.samplers[s],
            _ => &[],
        }
    }
    pub fn viewports(&self) -> &[Viewport] {
        &self.b.viewports
    }
    pub fn scissors(&self) -> &[Rect] {
        &self.b.scissors
    }
    pub fn rasterizer_state(&self) -> u32 {
        self.b.pso.rasterizer
    }
    /// (blend state id, blend factor, sample mask).
    pub fn blend_state(&self) -> (u32, [f32; 4], u32) {
        (
            self.b.pso.blend,
            self.b.dynamic.blend_factor,
            self.b.pso.sample_mask,
        )
    }
    /// (depth-stencil state id, stencil ref).
    pub fn depth_stencil_state(&self) -> (u32, u32) {
        (self.b.pso.depth_stencil, self.b.dynamic.stencil_ref)
    }
    /// Bound render targets and depth target (view 0 = none).
    pub fn render_targets(&self) -> (&[Target], Target) {
        (&self.targets[..self.n_targets], self.depth)
    }

    // ------------------------------------------------------------ clears and passes

    /// Persistent pass bindings are enabled for this recorder and supported by its consumer.
    fn persist_active(&self) -> bool {
        persist_pass()
            && !self.is_chunk()
            && self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_PERSIST_PASS
    }

    /// True if view or texture `id` names (or aliases) a currently bound render/depth target.
    fn is_bound_target(&self, id: u32) -> bool {
        let res = self.view_resource.get(&id).copied().unwrap_or(id);
        let check = |t: Target| {
            if t.view == 0 {
                return false;
            }
            if t.view == id {
                return true;
            }
            match self.view_resource.get(&t.view) {
                Some(&t_res) => t_res == res,
                // Unknown target view: conservatively assume bound so the pass ends.
                None => true,
            }
        };
        self.targets[..self.n_targets].iter().any(|&t| check(t)) || check(self.depth)
    }

    /// True if a held clear targets a view of texture `id` (or a view unknown to this recorder).
    fn clear_held_on(&self, id: u32) -> bool {
        let on = |view: u32| self.view_resource.get(&view).is_none_or(|&r| r == id);
        for (c, t) in self.clear_color.iter().zip(&self.targets) {
            if c.is_some() && on(t.view) {
                return true;
            }
        }
        (self.clear_depth.is_some() || self.clear_stencil.is_some()) && on(self.depth.view)
    }

    /// Resets every graphics `sent_*` shadow to the consumer's empty baseline and marks all
    /// bindings dirty so the next `sync` sends everything currently bound.
    pub(super) fn reset_sent_shadows(&mut self) {
        self.sent_pso = None;
        // the consumer starts each legacy/reset pass without a geometry shader (or tessellation)
        self.sent_gs = Some(0);
        self.sent_tess = Some((0, 0));
        self.sent_depth_bounds = (0.0, 1.0);
        self.sent_dynamic = None;
        self.sent_vbs = [VertexBuffer::default(); VBS];
        self.sent_vb_sizes = [u32::MAX; VBS];
        self.sent_ib = None;
        self.sent_cbs = [[Cb::default(); CBS]; STAGES];
        self.sent_srvs = [[0; SRVS]; STAGES];
        self.sent_samplers = [[0; SAMPLERS]; STAGES];
        self.sent_ps_uavs = [0; UAVS];
        self.mark_all_bindings();
        for (dirty, bytes) in self.b.cb_bytes_dirty.iter_mut().zip(&self.b.cb_bytes) {
            for (d, b) in dirty.iter_mut().zip(bytes) {
                *d = !b.is_empty();
            }
        }
        self.viewports_dirty = !self.b.viewports.is_empty();
        self.scissors_dirty = !self.b.scissors.is_empty();
    }

    /// Leaves persistent-pass mode cleanly before splicing a self-contained chunk (must be
    /// called outside a pass).
    pub(super) fn exit_persist_mode(&mut self) {
        if self.persist_sent {
            self.tx.push(&Ext::PersistPass { persist: false });
            self.persist_sent = false;
            self.reset_sent_shadows();
        }
    }

    pub fn clear_render_target(&mut self, rtv: u32, color: [f32; 4]) {
        if rtv == 0 {
            return;
        }
        #[cfg(test)]
        self.test_op(TestOp::ClearRtv(rtv, color));
        let mut bound = false;
        for i in 0..self.n_targets {
            if self.targets[i].view == rtv {
                bound = true;
                self.clear_color[i] = Some(color);
            }
        }
        if bound || self.is_bound_target(rtv) || !self.persist_active() {
            // Clearing a bound target (or in legacy mode): end the pass; the next draw starts
            // one that clears.
            self.end_pass();
            if !bound {
                self.tx.push(&Cmd::ClearRenderTargetView { rtv, color });
            }
        } else {
            // Finding 9 under PersistPass: unbound clear stays in stream order without ending
            // the open pass.
            self.tx.push(&Cmd::ClearRenderTargetView { rtv, color });
        }
    }

    /// `flags`: D3D11_CLEAR_DEPTH (1) | D3D11_CLEAR_STENCIL (2).
    pub fn clear_depth_stencil(&mut self, dsv: u32, flags: u32, depth: f32, stencil: u8) {
        if dsv == 0 || flags & 3 == 0 {
            return;
        }
        #[cfg(test)]
        self.test_op(TestOp::ClearDsv(dsv, flags & 3));
        if dsv == self.depth.view {
            self.end_pass();
            if flags & 1 != 0 {
                self.clear_depth = Some(depth);
            }
            if flags & 2 != 0 {
                self.clear_stencil = Some(stencil);
            }
        } else if self.is_bound_target(dsv) || !self.persist_active() {
            self.end_pass();
            self.tx.push(&Cmd::ClearDepthStencilView {
                dsv,
                flags: flags & 3,
                depth,
                stencil,
            });
        } else {
            self.tx.push(&Cmd::ClearDepthStencilView {
                dsv,
                flags: flags & 3,
                depth,
                stencil,
            });
        }
    }

    /// Creates the shaders and pipeline states used by [`Self::clear_rects`].
    pub fn create_rect_clear_objects(&mut self) -> RectClearObjects {
        use vmmate_gpucmd::cmd::{DepthStencilDesc, RasterizerDesc, StencilFace};
        let vs = self.create_shader(ShaderStage::Vertex, &rectclear::vs(false));
        let vs_layered = self.create_shader(ShaderStage::Vertex, &rectclear::vs(true));
        let ps_float = self.create_shader(ShaderStage::Pixel, &rectclear::ps(ColorKind::Float));
        let ps_uint = self.create_shader(ShaderStage::Pixel, &rectclear::ps(ColorKind::Uint));
        let ps_sint = self.create_shader(ShaderStage::Pixel, &rectclear::ps(ColorKind::Sint));
        let raster = self.create_rasterizer_state(RasterizerDesc {
            fill: 3,
            cull: 1,
            front_ccw: false,
            depth_bias: 0,
            depth_bias_clamp: 0.0,
            slope_scaled_depth_bias: 0.0,
            depth_clip: true,
            scissor: true,
            multisample: false,
            antialiased_line: false,
        });
        let face = StencilFace {
            fail: 3,
            depth_fail: 3,
            pass: 3,
            func: 8,
        };
        let mut make_depth = |flags: u32| {
            let d = flags & 1 != 0;
            let s = flags & 2 != 0;
            self.create_depth_stencil_state(DepthStencilDesc {
                depth_enable: d,
                depth_write: d,
                depth_func: 8,
                stencil_enable: s,
                stencil_read_mask: 0xff,
                stencil_write_mask: 0xff,
                front: face,
                back: face,
            })
        };
        let depth = [make_depth(1), make_depth(2), make_depth(3)];
        let no_depth = make_depth(0);
        RectClearObjects {
            vs,
            vs_layered,
            ps_float,
            ps_uint,
            ps_sint,
            raster,
            depth,
            no_depth,
        }
    }

    /// Clears `rects` of `target` (`layers` slices, `w` x `h` texels) by drawing scissored
    /// triangles, restoring every pipeline, binding, target and depth-bounds state afterwards.
    /// Only `target` is bound meanwhile: a smaller attachment beside it would bound the pass's
    /// render area. The open pass goes on when `target` is its only attachment.
    pub fn clear_rects(
        &mut self,
        o: &RectClearObjects,
        target: Target,
        layers: u32,
        (w, h): (u32, u32),
        what: RectClear,
        rects: &[[u32; 4]],
    ) {
        if target.view == 0 || rects.is_empty() || layers == 0 {
            return;
        }
        if let RectClear::Depth { flags, .. } = what
            && flags & 3 == 0
        {
            return;
        }
        let mut s = SavedState::cleared();
        match what {
            RectClear::Color { .. } => {
                s.targets[0] = target;
                s.n_targets = 1;
            }
            RectClear::Depth { .. } => {
                s.depth = target;
            }
        }
        let saved_bounds = self.depth_bounds;
        self.depth_bounds = (0.0, 1.0);
        self.exchange_state(&mut s);
        self.set_shader(
            ShaderStage::Vertex,
            if layers > 1 { o.vs_layered } else { o.vs },
        );
        let (ps, ds, stencil_ref) = match what {
            RectClear::Color { kind, .. } => (
                match kind {
                    ColorKind::Float => o.ps_float,
                    ColorKind::Uint => o.ps_uint,
                    ColorKind::Sint => o.ps_sint,
                },
                o.no_depth,
                0,
            ),
            RectClear::Depth { flags, stencil, .. } => {
                (0, o.depth[((flags & 3) - 1) as usize], u32::from(stencil))
            }
        };
        self.set_shader(ShaderStage::Pixel, ps);
        self.set_input_layout(0);
        self.set_topology(4);
        self.set_rasterizer_state(o.raster);
        self.set_depth_stencil_state(ds, stencil_ref);
        self.set_blend_state(0, [1.0; 4], u32::MAX);
        self.set_viewports(&[Viewport {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }]);
        let z = match what {
            RectClear::Depth { depth, .. } if !depth.is_nan() => depth.clamp(0.0, 1.0),
            _ => 0.0,
        };
        let mut vs_cb = [0u8; 16];
        vs_cb[0..4].copy_from_slice(&z.to_le_bytes());
        self.set_constant_bytes(ShaderStage::Vertex, 0, &vs_cb);
        if let RectClear::Color { value, .. } = what {
            let mut ps_cb = [0u8; 16];
            for (i, w) in value.iter().enumerate() {
                ps_cb[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
            }
            self.set_constant_bytes(ShaderStage::Pixel, 0, &ps_cb);
        }
        for &[l, t, r, b] in rects {
            self.set_scissors(&[Rect {
                left: l.min(i32::MAX as u32) as i32,
                top: t.min(i32::MAX as u32) as i32,
                right: r.min(i32::MAX as u32) as i32,
                bottom: b.min(i32::MAX as u32) as i32,
            }]);
            self.draw(3, layers, 0, 0);
        }
        self.depth_bounds = saved_bounds;
        self.exchange_state(&mut s);
    }

    /// Emits clears pending on the bound targets as out-of-pass clears.
    fn flush_clears(&mut self) {
        for i in 0..RTS {
            if let Some(color) = self.clear_color[i].take() {
                let rtv = self.targets[i].view;
                self.tx.push(&Cmd::ClearRenderTargetView { rtv, color });
            }
        }
        let (d, s) = (self.clear_depth.take(), self.clear_stencil.take());
        if d.is_some() || s.is_some() {
            self.tx.push(&Cmd::ClearDepthStencilView {
                dsv: self.depth.view,
                flags: u32::from(d.is_some()) | (u32::from(s.is_some()) << 1),
                depth: d.unwrap_or(1.0),
                stencil: s.unwrap_or(0),
            });
        }
    }

    /// [`Self::end_pass`] for a readback, a wait or a flush the app did not ask for: counted as
    /// a pass split (`bstats::col::PASS_SPLIT`) when a pass was open.
    fn split_pass(&mut self) {
        if self.in_pass {
            crate::bstats::add(crate::bstats::col::PASS_SPLIT, 1);
        }
        self.end_pass();
    }

    fn end_pass(&mut self) {
        if self.in_pass {
            self.tx.push(&Cmd::EndPass);
            self.in_pass = false;
            // An asynchronous executor encodes while the app records: hand it what is
            // there every so often (a wake is cheap), so a Map or Present that waits for
            // the GPU finds little left to encode.
            if self.tx.asynk.is_some()
                && self.tx.commands - self.tx.kicked_commands >= ASYNC_BATCH_COMMANDS
            {
                self.tx.commit_kick();
            }
        }
    }

    fn begin_pass(&mut self) {
        self.cb_changed();
        let mut colors = [ColorAttachment {
            rtv: 0,
            load: LoadAction::Load,
            clear: [0.0; 4],
        }; RTS];
        for (i, c) in colors.iter_mut().enumerate().take(self.n_targets) {
            c.rtv = self.targets[i].view;
            if let Some(col) = self.clear_color[i].take() {
                c.load = LoadAction::Clear;
                c.clear = col;
            }
        }
        let (d, s) = (self.clear_depth.take(), self.clear_stencil.take());
        let load = |clear: bool| {
            if clear {
                LoadAction::Clear as u32
            } else {
                LoadAction::Load as u32
            }
        };
        let depth = DepthAttachment {
            dsv: self.depth.view,
            depth_load: load(d.is_some()),
            clear_depth: d.unwrap_or(0.0),
            stencil_load: load(s.is_some()),
            clear_stencil: s.unwrap_or(0),
        };
        let persist = self.persist_active();
        if persist && !self.persist_sent {
            self.tx.push(&Ext::PersistPass { persist: true });
            self.persist_sent = true;
            self.reset_sent_shadows();
        }
        self.tx.push(&Cmd::BeginPass {
            colors: List::Slice(&colors[..self.n_targets]),
            depth,
        });
        self.in_pass = true;
        if !persist {
            self.reset_sent_shadows();
        }
    }

    /// Every binding slot must be compared again (a new pass was sent nothing; ClearState).
    fn mark_all_bindings(&mut self) {
        self.cb_changed();
        self.dirty_vbs = Dirty::all(VBS);
        self.dirty_cbs = [((1u32 << CBS) - 1) as u16; STAGES];
        self.dirty_srvs = [Dirty::all(SRVS); STAGES];
        self.dirty_samplers = [Dirty::all(SAMPLERS); STAGES];
        self.dirty_ps_uavs = Dirty::all(UAVS);
    }

    /// Opens a pass if needed and sends the state the draw needs that the pass lacks.
    fn sync(&mut self, indexed: bool) {
        self.cb_changed();
        if self.b.ps_uav_any || self.so_bound {
            self.uav_writes += 1;
        }
        if !self.in_pass {
            if self.readback_due != 0 {
                self.submit_readback_due();
            }
            self.begin_pass();
        }
        if self.full_sync {
            self.mark_all_bindings();
        }
        let mut pso = self.b.pso;
        pso.blend = self.draw_blend().unwrap_or(pso.blend);
        let tx = &mut self.tx;
        if self.sent_pso != Some(pso) {
            tx.push(&Cmd::SetState { state: pso });
            self.sent_pso = Some(pso);
        }
        if self.sent_dynamic != Some(self.b.dynamic) {
            tx.push(&Cmd::SetDynamic {
                state: self.b.dynamic,
            });
            self.sent_dynamic = Some(self.b.dynamic);
        }
        if self.sent_depth_bounds != self.depth_bounds {
            let (min, max) = self.depth_bounds;
            tx.push(&Ext::DepthBounds { min, max });
            self.sent_depth_bounds = self.depth_bounds;
        }
        if self.viewports_dirty {
            tx.push(&Cmd::SetViewports {
                viewports: List::Slice(&self.b.viewports),
            });
            self.viewports_dirty = false;
        }
        if self.scissors_dirty {
            tx.push(&Cmd::SetScissors {
                rects: List::Slice(&self.b.scissors),
            });
            self.scissors_dirty = false;
        }
        let (lo, hi) = diff_window(&self.b.vbs, &self.sent_vbs, self.dirty_vbs);
        self.dirty_vbs = Dirty::NONE;
        if lo < hi {
            tx.push(&Cmd::SetVertexBuffers {
                start_slot: lo as u32,
                buffers: List::Slice(&self.b.vbs[lo..hi]),
            });
            self.sent_vbs[lo..hi].copy_from_slice(&self.b.vbs[lo..hi]);
            self.sent_vb_sizes[lo..hi].fill(u32::MAX);
        }
        let changed = |i: &usize| self.vb_sizes[*i] != self.sent_vb_sizes[*i];
        if let (Some(lo), Some(hi)) = ((0..VBS).find(changed), (0..VBS).rfind(changed)) {
            tx.push(&Ext::VertexBufferSizes {
                start_slot: lo as u32,
                sizes: List::Slice(&self.vb_sizes[lo..=hi]),
            });
            self.sent_vb_sizes[lo..=hi].copy_from_slice(&self.vb_sizes[lo..=hi]);
        }
        if indexed && self.sent_ib != Some(self.b.ib) {
            let (buffer, format, offset) = self.b.ib;
            tx.push(&Cmd::SetIndexBuffer {
                buffer,
                format,
                offset,
            });
            self.sent_ib = Some(self.b.ib);
        }
        // The geometry stage only where the consumer runs geometry shaders (an older
        // one rejects its bindings); draws with one bound are skipped there instead.
        let geometry = tx.prod.consumer_minor() >= 6;
        if geometry && self.sent_gs != Some(self.b.gs) {
            tx.push(&Ext::SetGeometryShader { shader: self.b.gs });
            self.sent_gs = Some(self.b.gs);
        }
        // Tessellation likewise (1.20): a pair only (the executor refuses half of one; the
        // COM layer skips draws while only one is bound, `set_unexecuted_stage`).
        let tess = tx.prod.consumer_minor() >= 20;
        if tess {
            let pair = match self.b.tess {
                (h, d) if h != 0 && d != 0 => (h, d),
                _ => (0, 0),
            };
            if self.sent_tess != Some(pair) {
                tx.push(&Ext::SetTessShaders {
                    hs: pair.0,
                    ds: pair.1,
                });
                self.sent_tess = Some(pair);
            }
        }
        let stages = if tess {
            STAGES
        } else if geometry {
            3
        } else {
            2
        };
        for s in 0..stages {
            let stage = stage_of(s);
            let mut mask = std::mem::take(&mut self.dirty_cbs[s]);
            while mask != 0 {
                let slot = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let cb = self.b.cbs[s][slot];
                if cb.buffer != 0
                    && !self.dyncb.is_empty()
                    && let Some((slab_id, slice_off, byte_width, version)) =
                        self.dyncb.slice_of(cb.buffer)
                {
                    let from = cb.offset.min(byte_width);
                    let avail = byte_width - from;
                    let eff_size = if cb.size == 0 {
                        avail
                    } else {
                        cb.size.min(avail)
                    };
                    if eff_size == 0 {
                        let sentinel = Cb {
                            buffer: u32::MAX,
                            offset: 0,
                            size: 0,
                        };
                        if self.sent_cbs[s][slot] != sentinel
                            || self.sent_inline[s][slot] != version
                        {
                            let zeros = [0u8; 16];
                            tx.push(&Cmd::SetConstantBytes {
                                stage,
                                slot: slot as u32,
                                bytes: &zeros,
                            });
                            self.sent_cbs[s][slot] = sentinel;
                            self.sent_inline[s][slot] = version;
                        }
                    } else {
                        let wire_cb = Cb {
                            buffer: slab_id,
                            offset: slice_off.saturating_add(from),
                            size: eff_size,
                        };
                        if wire_cb != self.sent_cbs[s][slot] {
                            tx.push(&Cmd::SetConstantBuffer {
                                stage,
                                slot: slot as u32,
                                buffer: wire_cb.buffer,
                                offset: wire_cb.offset,
                                size: wire_cb.size,
                            });
                            self.sent_cbs[s][slot] = wire_cb;
                            self.sent_inline[s][slot] = version;
                        }
                    }
                    continue;
                }
                let inline = if cb.buffer != 0 && !self.inline_cbs.is_empty() {
                    self.inline_cbs.get(&cb.buffer)
                } else {
                    None
                };
                if let Some(c) = inline {
                    if cb != self.sent_cbs[s][slot] || c.version != self.sent_inline[s][slot] {
                        let len = c.bytes.len();
                        let from = (cb.offset as usize).min(len);
                        let to = match cb.size {
                            0 => len,
                            n => (from + n as usize).min(len),
                        };
                        // A range past the end reads zeros (the executor pads to what
                        // the shader declares); an empty one would unbind the slot.
                        let zeros = [0u8; 16];
                        let bytes = if from < to {
                            &c.bytes[from..to]
                        } else {
                            &zeros[..]
                        };
                        if let Some(k) = tx.chunk.as_mut()
                            && (c.version == 0 || k.is_external(cb.buffer))
                        {
                            k.foreign_inline(
                                cb.buffer,
                                cb.offset,
                                cb.size,
                                "an inline constant buffer it did not write, read by a draw",
                            );
                        }
                        crate::bstats::add(crate::bstats::col::COPY_BYTES, bytes.len() as u64);
                        crate::bstats::add(crate::bstats::col::COPY_CB_BYTES, bytes.len() as u64);
                        tx.push(&Cmd::SetConstantBytes {
                            stage,
                            slot: slot as u32,
                            bytes,
                        });
                        self.sent_cbs[s][slot] = cb;
                        self.sent_inline[s][slot] = c.version;
                        self.inline_sends += 1;
                    }
                    continue;
                }
                if self.b.cb_bytes[s][slot].is_empty() && cb != self.sent_cbs[s][slot] {
                    tx.push(&Cmd::SetConstantBuffer {
                        stage,
                        slot: slot as u32,
                        buffer: cb.buffer,
                        offset: cb.offset,
                        size: cb.size,
                    });
                    self.sent_cbs[s][slot] = cb;
                }
            }
            // (one compare of the stage's flags first: the slot walk reloads self.b after each push)
            if self.b.cb_bytes_dirty[s] != [false; CBS] {
                for slot in 0..CBS {
                    if self.b.cb_bytes_dirty[s][slot] {
                        tx.push(&Cmd::SetConstantBytes {
                            stage,
                            slot: slot as u32,
                            bytes: &self.b.cb_bytes[s][slot],
                        });
                        // Sentinel so unbinding back to Cb::default() across a persisted pass
                        // sees a change and emits SetConstantBuffer(0).
                        self.sent_cbs[s][slot] = Cb {
                            buffer: u32::MAX,
                            offset: 0,
                            size: 0,
                        };
                        self.sent_inline[s][slot] = 0;
                        self.b.cb_bytes_dirty[s][slot] = false;
                    }
                }
            }
            let (lo, hi) = diff_window(&self.b.srvs[s], &self.sent_srvs[s], self.dirty_srvs[s]);
            self.dirty_srvs[s] = Dirty::NONE;
            if lo < hi {
                tx.push(&Cmd::SetShaderResources {
                    stage,
                    start_slot: lo as u32,
                    views: List::Slice(&self.b.srvs[s][lo..hi]),
                });
                self.sent_srvs[s][lo..hi].copy_from_slice(&self.b.srvs[s][lo..hi]);
            }
            let (lo, hi) = diff_window(
                &self.b.samplers[s],
                &self.sent_samplers[s],
                self.dirty_samplers[s],
            );
            self.dirty_samplers[s] = Dirty::NONE;
            if lo < hi {
                tx.push(&Cmd::SetSamplers {
                    stage,
                    start_slot: lo as u32,
                    samplers: List::Slice(&self.b.samplers[s][lo..hi]),
                });
                self.sent_samplers[s][lo..hi].copy_from_slice(&self.b.samplers[s][lo..hi]);
            }
        }
        let (lo, hi) = diff_window(&self.b.ps_uavs, &self.sent_ps_uavs, self.dirty_ps_uavs);
        self.dirty_ps_uavs = Dirty::NONE;
        if lo < hi {
            tx.push(&Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Pixel,
                start_slot: lo as u32,
                views: List::Slice(&self.b.ps_uavs[lo..hi]),
                counts: List::Slice(&[]),
            });
            self.sent_ps_uavs[lo..hi].copy_from_slice(&self.b.ps_uavs[lo..hi]);
        }
    }

    /// Sends the compute state changes since the last dispatch (the consumer keeps
    /// compute state across passes).
    fn sync_compute(&mut self) {
        let (tx, cs, sent) = (&mut self.tx, &self.b.cs, &mut self.sent_cs);
        if cs.shader != sent.shader {
            tx.push(&Ext::SetComputeShader { shader: cs.shader });
        }
        for slot in 0..CBS {
            let cb = cs.cbs[slot];
            if cb.buffer != 0
                && !self.dyncb.is_empty()
                && let Some((slab_id, slice_off, byte_width, version)) =
                    self.dyncb.slice_of(cb.buffer)
            {
                if cb != sent.cbs[slot] || version != self.sent_inline_cs[slot] {
                    let from = cb.offset.min(byte_width);
                    let avail = byte_width - from;
                    let eff_size = if cb.size == 0 {
                        avail
                    } else {
                        cb.size.min(avail)
                    };
                    if eff_size == 0 {
                        let zeros = [0u8; 16];
                        tx.push(&Cmd::SetConstantBytes {
                            stage: ShaderStage::Compute,
                            slot: slot as u32,
                            bytes: &zeros,
                        });
                    } else {
                        tx.push(&Cmd::SetConstantBuffer {
                            stage: ShaderStage::Compute,
                            slot: slot as u32,
                            buffer: slab_id,
                            offset: slice_off.saturating_add(from),
                            size: eff_size,
                        });
                    }
                    self.sent_inline_cs[slot] = version;
                }
                continue;
            }
            // Inline constant buffers go as bytes, as for the draw stages (the consumer
            // keeps them in its compute state): a Direct3D 12 root-constants buffer read by
            // compute shaders stays inline instead of renamed per update.
            let inline = if cb.buffer != 0 && !self.inline_cbs.is_empty() {
                self.inline_cbs.get(&cb.buffer)
            } else {
                None
            };
            if let Some(c) = inline {
                if cb != sent.cbs[slot] || c.version != self.sent_inline_cs[slot] {
                    let len = c.bytes.len();
                    let from = (cb.offset as usize).min(len);
                    let to = match cb.size {
                        0 => len,
                        n => (from + n as usize).min(len),
                    };
                    let zeros = [0u8; 16];
                    let bytes = if from < to {
                        &c.bytes[from..to]
                    } else {
                        &zeros[..]
                    };
                    if let Some(k) = tx.chunk.as_mut()
                        && (c.version == 0 || k.is_external(cb.buffer))
                    {
                        k.foreign_inline(
                            cb.buffer,
                            cb.offset,
                            cb.size,
                            "an inline constant buffer it did not write, read by a dispatch",
                        );
                    }
                    crate::bstats::add(crate::bstats::col::COPY_BYTES, bytes.len() as u64);
                    crate::bstats::add(crate::bstats::col::COPY_CB_BYTES, bytes.len() as u64);
                    tx.push(&Cmd::SetConstantBytes {
                        stage: ShaderStage::Compute,
                        slot: slot as u32,
                        bytes,
                    });
                    self.sent_inline_cs[slot] = c.version;
                    self.inline_sends += 1;
                }
                continue;
            }
            self.sent_inline_cs[slot] = 0;
            if cb != sent.cbs[slot] {
                tx.push(&Cmd::SetConstantBuffer {
                    stage: ShaderStage::Compute,
                    slot: slot as u32,
                    buffer: cb.buffer,
                    offset: cb.offset,
                    size: cb.size,
                });
            }
        }
        let (lo, hi) = diff_range(&cs.srvs, &sent.srvs);
        if lo < hi {
            tx.push(&Cmd::SetShaderResources {
                stage: ShaderStage::Compute,
                start_slot: lo as u32,
                views: List::Slice(&cs.srvs[lo..hi]),
            });
        }
        let (lo, hi) = diff_range(&cs.samplers, &sent.samplers);
        if lo < hi {
            tx.push(&Cmd::SetSamplers {
                stage: ShaderStage::Compute,
                start_slot: lo as u32,
                samplers: List::Slice(&cs.samplers[lo..hi]),
            });
        }
        let (lo, hi) = diff_range(&cs.uavs, &sent.uavs);
        if lo < hi {
            tx.push(&Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: lo as u32,
                views: List::Slice(&cs.uavs[lo..hi]),
                counts: List::Slice(&[]),
            });
        }
        *sent = *cs;
    }

    /// Dispatch / DispatchIndirect / UAV clears / CopyStructureCount run outside passes,
    /// like transfers: pending clears go out first (the compute work may read the
    /// targets), then the pass ends.
    fn compute_cmd(&mut self, cmd: &Ext<'_>) {
        self.compute_cmd_gated(cmd, None);
    }

    /// [`Recorder::compute_cmd`] with a count gate sent right before `cmd` (a
    /// DispatchIndirect), after the compute state it syncs.
    fn compute_cmd_gated(&mut self, cmd: &Ext<'_>, gate: Option<CountGate>) {
        if self.cs_a8_uavs != 0
            && matches!(cmd, Ext::Dispatch { .. } | Ext::DispatchIndirect { .. })
        {
            self.note_a8_dispatch();
        }
        self.uav_writes += 1;
        if self.readback_due != 0 {
            self.submit_readback_due();
        }
        self.flush_clears();
        self.end_pass();
        if matches!(cmd, Ext::Dispatch { .. } | Ext::DispatchIndirect { .. }) {
            self.sync_compute();
        }
        if gate.is_some() {
            self.push_call();
        }
        if let Some(g) = gate {
            self.tx.push(&Ext::IndirectCount {
                buffer: g.buffer,
                offset: g.offset,
                index: g.index,
                work: g.work,
            });
        }
        self.tx.push(cmd);
    }

    pub fn dispatch(&mut self, x: u32, y: u32, z: u32) {
        let max = limits::DISPATCH_GROUPS;
        if x == 0 || y == 0 || z == 0 || x > max || y > max || z > max {
            return; // D3D11: nothing runs (the debug layer reports counts over the limit)
        }
        if let Some(s) = self.pipe_stats.as_deref_mut() {
            let threads = self
                .stage_shapes
                .as_ref()
                .and_then(|m| m.get(&self.b.cs.shader))
                .map_or(0, |t| t.threads);
            s.add_dispatch([x, y, z], threads);
        }
        self.compute_cmd(&Ext::Dispatch { x, y, z });
    }

    /// DispatchIndirect: group counts from 3 u32s at byte `offset` of `buffer`.
    pub fn dispatch_indirect(&mut self, buffer: u32, offset: u32) {
        if buffer != 0 && offset.is_multiple_of(4) {
            #[cfg(test)]
            self.test_draws
                .push(TestDraw::DispatchIndirect(buffer, offset));
            self.compute_cmd(&Ext::DispatchIndirect { buffer, offset });
        }
    }

    /// [`Recorder::dispatch_indirect`] with D3D12 ExecuteIndirect's count gate sent right
    /// before it. Err(Consumer) for a gate on a consumer older than 1.33 (nothing sent).
    pub fn dispatch_indirect_gated(
        &mut self,
        buffer: u32,
        offset: u32,
        gate: Option<CountGate>,
    ) -> Result<(), IndirectFallback> {
        let Some(g) = gate else {
            self.dispatch_indirect(buffer, offset);
            return Ok(());
        };
        if self.tx.prod.consumer_minor() < vmmate_gpucmd::MINOR_INDIRECT_COUNT {
            return Err(IndirectFallback::Consumer);
        }
        if buffer == 0 || !offset.is_multiple_of(4) || !g.offset.is_multiple_of(4) {
            return Ok(());
        }
        if g.buffer != 0 {
            self.materialize(g.buffer);
        }
        #[cfg(test)]
        {
            self.test_draws
                .push(TestDraw::Gate(g.buffer, g.offset, g.index));
            self.test_draws
                .push(TestDraw::DispatchIndirect(buffer, offset));
        }
        self.compute_cmd_gated(&Ext::DispatchIndirect { buffer, offset }, gate);
        Ok(())
    }

    /// ClearUnorderedAccessViewUint (`float` false) / ...Float (`values` as f32 bits).
    pub fn clear_uav(&mut self, view: u32, float: bool, values: [u32; 4]) {
        #[cfg(test)]
        self.test_op(TestOp::ClearUav(view, float, values));
        if view != 0 {
            self.compute_cmd(&Ext::ClearUnorderedAccessView {
                view,
                float,
                values,
            });
        }
    }

    pub fn copy_structure_count(&mut self, dst: u32, offset: u32, view: u32) {
        if dst != 0 && view != 0 && offset.is_multiple_of(4) {
            self.compute_cmd(&Ext::CopyStructureCount { dst, offset, view });
        }
    }

    /// DrawInstancedIndirect / DrawIndexedInstancedIndirect with the arguments read by the
    /// GPU where they are (protocol 1.24, `Ext::DrawIndirect` / `Ext::DrawIndexedIndirect`;
    /// the executor checks them against the bound buffers on the GPU). Err: the caller reads
    /// the arguments back and records the direct draw, because the consumer is older or the
    /// bound state needs the counts on the CPU (counted per cause, [`Recorder::indirect_counts`]).
    /// `buffer` and `offset` were range-checked by the caller.
    pub fn draw_indirect(
        &mut self,
        buffer: u32,
        offset: u32,
        indexed: bool,
    ) -> Result<(), IndirectFallback> {
        self.draw_indirect_gated(buffer, offset, indexed, None)
    }

    /// Whether the consumer runs D3D12 ExecuteIndirect call headers and root arguments on the
    /// GPU (protocol 1.34: `Ext::IndirectCall`, `Ext::BufferVa`).
    pub fn supports_indirect_call(&self) -> bool {
        self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_INDIRECT_CALL
    }

    /// Whether the consumer built its root fill kernel (GPU hello `INDIRECT_ROOTS`):
    /// ExecuteIndirect calls whose records set root arguments take the GPU route
    /// only then, the CPU route (counted, `CpuRoute::FillKernel`) otherwise.
    pub fn supports_root_fill(&self) -> bool {
        self.supports_indirect_call()
            && self
                .gpu_hello()
                .is_some_and(|h| h.flags & vmmate_gpucmd::hello_flags::INDIRECT_ROOTS != 0)
    }

    /// Buffer `id` holds the D3D12 GPU virtual addresses `va..va + len` (`Ext::BufferVa`), or
    /// with `len` 0 no longer does (the D3D12 resource is gone while its buffer may live on, held
    /// by a descriptor). False when nothing was registered: an older
    /// consumer, or the executor's table already holds `vmmate_gpucmd::roots::MAX_ENTRIES`
    /// buffers (the caller takes the CPU route).
    pub fn buffer_va(&mut self, id: u32, va: u64, len: u64) -> bool {
        if id == 0 || !self.supports_indirect_call() {
            return false;
        }
        if len == 0 {
            if self.root_vas.remove(&id) {
                self.tx.push(&Ext::BufferVa {
                    buffer: id,
                    va,
                    len: 0,
                });
            }
            return true;
        }
        if !self.root_vas.contains(&id) && self.root_vas.len() >= vmmate_gpucmd::roots::MAX_ENTRIES
        {
            return false;
        }
        self.materialize(id);
        self.root_vas.insert(id);
        self.tx.push(&Ext::BufferVa {
            buffer: id,
            va,
            len,
        });
        true
    }

    /// Buffers the executor's address table holds now ([`Recorder::buffer_va`]).
    pub fn root_va_count(&self) -> usize {
        self.root_vas.len()
    }

    /// Begins a D3D12 ExecuteIndirect call on the GPU route (`Ext::IndirectCall`: `n` records
    /// from byte `first` of buffer `args`, `stride` apart, the command at byte `at` of each,
    /// `ops` from `vmmate_gpucmd::roots::encode`). The header goes out with the call's first
    /// gated command that reaches the ring, after that command's state sync and right before
    /// its gate, so the consumer prepares the call with the state its commands run with.
    pub fn begin_indirect_call(
        &mut self,
        args: u32,
        first: u32,
        stride: u32,
        n: u32,
        at: u32,
        ops: Vec<u32>,
    ) {
        self.materialize(args);
        self.call = Some(PendingCall {
            args,
            first,
            stride,
            n,
            at,
            ops,
        });
        self.call_sent = false;
    }

    /// `Ext::ShaderReplay` (protocol 1.36, docs/designs/shader-replay.md) for the controller's
    /// replay run, submitted: returns the fence that completes once the executor finished the
    /// replay, None (nothing sent) when the consumer predates it.
    pub fn shader_replay(&mut self) -> Option<u64> {
        if self.tx.prod.consumer_minor() < vmmate_gpucmd::shaderpack::MINOR {
            return None;
        }
        self.end_pass();
        self.tx.push(&Ext::ShaderReplay);
        self.flush();
        Some(self.submitted_fence())
    }

    /// Ends the call [`Recorder::begin_indirect_call`] began: `Ext::IndirectCallEnd` when its
    /// header went out (none of its commands reached the ring: nothing).
    pub fn end_indirect_call(&mut self) {
        if self.call.take().is_some() && self.call_sent {
            #[cfg(test)]
            self.test_draws.push(TestDraw::CallEnd);
            self.tx.push(&Ext::IndirectCallEnd);
        }
        self.call_sent = false;
    }

    /// The pending call header, once (before the first gate that goes out).
    fn push_call(&mut self) {
        if self.call_sent {
            return;
        }
        let Some(c) = self.call.as_ref() else {
            return;
        };
        #[cfg(test)]
        self.test_draws.push(TestDraw::Call(c.n));
        self.tx.push(&Ext::IndirectCall {
            args: c.args,
            first: c.first,
            stride: c.stride,
            n: c.n,
            at: c.at,
            ops: List::Slice(&c.ops),
        });
        self.call_sent = true;
    }

    /// Whether D3D12 ExecuteIndirect's GPU route can run here (`gated`: with a count buffer;
    /// `draw`: draws, else dispatches): the same checks [`Recorder::draw_indirect_gated`] and
    /// [`Recorder::dispatch_indirect_gated`] make, taken once per call before any record is
    /// sent (nothing counted: the caller counts its own route).
    pub fn indirect12_ready(&self, gated: bool, draw: bool) -> Result<(), IndirectFallback> {
        let minor = self.tx.prod.consumer_minor();
        if (draw && minor < vmmate_gpucmd::MINOR_DRAW_INDIRECT)
            || (gated && minor < vmmate_gpucmd::MINOR_INDIRECT_COUNT)
        {
            return Err(IndirectFallback::Consumer);
        }
        if draw && self.so_infos.contains_key(&self.b.gs) {
            return Err(IndirectFallback::StreamOutput);
        }
        Ok(())
    }

    /// [`Recorder::draw_indirect`] with D3D12 ExecuteIndirect's count gate sent right before
    /// the draw (the consumer applies it to the next indirect command only). A gate falls
    /// back as [`IndirectFallback::Consumer`] on a consumer older than 1.33.
    pub fn draw_indirect_gated(
        &mut self,
        buffer: u32,
        offset: u32,
        indexed: bool,
        gate: Option<CountGate>,
    ) -> Result<(), IndirectFallback> {
        use IndirectFallback as Fallback;
        // the direct draw's own drops first: no readback for a draw nothing would draw
        if buffer == 0 || !offset.is_multiple_of(4) {
            return Ok(());
        }
        if self.b.unexecuted != 0 {
            self.skipped_draws += 1;
            super::prof::done(super::prof::Ev::SkippedDraw, super::prof::start(), 0);
            return Ok(());
        }
        if self.draw_blend().is_none() {
            self.a8_refused_draws += 1;
            return Ok(());
        }
        let why = if gate.is_some()
            && self.tx.prod.consumer_minor() < vmmate_gpucmd::MINOR_INDIRECT_COUNT
        {
            Some(Fallback::Consumer)
        } else {
            self.indirect_fallback()
        };
        if let Some(f) = why {
            self.indirect_fallbacks[f as usize] += 1;
            return Err(f);
        }
        if gate.is_some_and(|g| !g.offset.is_multiple_of(4)) {
            return Ok(());
        }
        self.materialize(buffer);
        if let Some(g) = gate.filter(|g| g.buffer != 0) {
            self.materialize(g.buffer);
        }
        #[cfg(test)]
        {
            if let Some(g) = gate {
                self.test_draws
                    .push(TestDraw::Gate(g.buffer, g.offset, g.index));
            }
            self.test_draws
                .push(TestDraw::DrawIndirect(buffer, offset, indexed));
        }
        self.indirect_gpu += 1;
        self.sync(indexed);
        if gate.is_some() {
            self.push_call();
        }
        if let Some(g) = gate {
            self.tx.push(&Ext::IndirectCount {
                buffer: g.buffer,
                offset: g.offset,
                index: g.index,
                work: g.work,
            });
        }
        self.tx.push(&if indexed {
            Ext::DrawIndexedIndirect { buffer, offset }
        } else {
            Ext::DrawIndirect { buffer, offset }
        });
        Ok(())
    }

    /// Why an indirect draw recorded now would need its arguments on the CPU (None: the GPU
    /// can read them).
    fn indirect_fallback(&self) -> Option<IndirectFallback> {
        if self.tx.prod.consumer_minor() < vmmate_gpucmd::MINOR_DRAW_INDIRECT {
            Some(IndirectFallback::Consumer)
        } else if self.so_infos.contains_key(&self.b.gs) {
            Some(IndirectFallback::StreamOutput)
        } else {
            None
        }
    }

    /// An indirect draw whose arguments [`Self::readback_buffer_at`] could not read back:
    /// on a chunk recorder the chunk spoiled (the list replays serially); on a broken stream
    /// nothing draws; otherwise (a fence wait that timed out, an upload heap that stayed
    /// full) the draw goes to the GPU route when the executor and the bound state allow it,
    /// which needs no wait, and is dropped only when they do not or `rescue` is false
    /// (`crate::indirect::rescue`).
    pub fn indirect_readback_failed(
        &mut self,
        buffer: u32,
        offset: u32,
        indexed: bool,
        rescue: bool,
    ) -> IndirectReadbackFailure {
        if self.is_chunk() {
            return IndirectReadbackFailure::Chunk;
        }
        if self.tx.broken {
            return IndirectReadbackFailure::Broken;
        }
        if !rescue {
            return IndirectReadbackFailure::RescueOff;
        }
        if let Some(f) = self.indirect_fallback() {
            return IndirectReadbackFailure::Lost(f);
        }
        match self.draw_indirect(buffer, offset, indexed) {
            Ok(()) => IndirectReadbackFailure::Rescued,
            Err(f) => IndirectReadbackFailure::Lost(f),
        }
    }

    /// An indirect draw's arguments read back into `dst` after the work recorded before (None),
    /// or, when that readback failed (a fence wait that timed out, an upload heap that stayed
    /// full, a chunk recorder), what became of the draw ([`Self::indirect_readback_failed`]).
    pub fn read_indirect_args(
        &mut self,
        buffer: u32,
        offset: u32,
        indexed: bool,
        rescue: bool,
        dst: &mut [u8],
    ) -> Option<IndirectReadbackFailure> {
        if self.readback_buffer_at(buffer, offset, dst) {
            return None;
        }
        Some(self.indirect_readback_failed(buffer, offset, indexed, rescue))
    }

    /// Marks the command stream broken, as a push that found the ring stuck does (tests).
    #[cfg(test)]
    pub(crate) fn break_stream(&mut self) {
        self.tx.broken = true;
    }

    /// Indirect draws recorded for the GPU to read, and those read back per
    /// [`IndirectFallback`] cause (index = the cause's value).
    pub fn indirect_counts(&self) -> (u64, [u64; IndirectFallback::COUNT]) {
        (self.indirect_gpu, self.indirect_fallbacks)
    }

    pub fn draw(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        start_vertex: u32,
        start_instance: u32,
    ) {
        if vertex_count == 0 || instance_count == 0 {
            return;
        }
        if self.b.unexecuted != 0 {
            self.skipped_draws += 1;
            super::prof::done(super::prof::Ev::SkippedDraw, super::prof::start(), 0);
            return;
        }
        if self.draw_blend().is_none() {
            self.a8_refused_draws += 1;
            return;
        }
        #[cfg(test)]
        self.test_draws.push(TestDraw::Draw(
            vertex_count,
            instance_count,
            start_vertex,
            start_instance,
        ));
        self.so_account(vertex_count, instance_count);
        self.count_draw(vertex_count, instance_count);
        self.sync(false);
        self.tx.push(&Cmd::Draw {
            vertex_count,
            instance_count,
            start_vertex,
            start_instance,
        });
    }

    pub fn draw_indexed(
        &mut self,
        index_count: u32,
        instance_count: u32,
        start_index: u32,
        base_vertex: i32,
        start_instance: u32,
    ) {
        if index_count == 0 || instance_count == 0 {
            return;
        }
        if self.b.unexecuted != 0 {
            self.skipped_draws += 1;
            super::prof::done(super::prof::Ev::SkippedDraw, super::prof::start(), 0);
            return;
        }
        if self.draw_blend().is_none() {
            self.a8_refused_draws += 1;
            return;
        }
        #[cfg(test)]
        self.test_draws.push(TestDraw::Indexed(
            index_count,
            instance_count,
            start_index,
            base_vertex,
            start_instance,
        ));
        self.so_account(index_count, instance_count);
        self.count_draw(index_count, instance_count);
        self.sync(true);
        self.tx.push(&Cmd::DrawIndexed {
            index_count,
            instance_count,
            start_index,
            base_vertex,
            start_instance,
        });
    }

    /// D3D12 DispatchMesh: the bound pipeline's mesh shader (in the vertex slot) and
    /// `amplification` (0: none) over `grid` thread groups, or over the three u32s the GPU
    /// reads at `indirect` = (buffer, offset) ([`mesh_grid`]). A consumer without mesh
    /// pipelines draws nothing.
    pub fn dispatch_mesh(
        &mut self,
        amplification: u32,
        grid: [u32; 3],
        indirect: Option<(u32, u32)>,
    ) {
        let Some([x, y, z, buffer, offset]) = mesh_grid(grid, indirect) else {
            return;
        };
        if !self.executes_mesh() {
            return;
        }
        if self.b.unexecuted != 0 {
            self.skipped_draws += 1;
            super::prof::done(super::prof::Ev::SkippedDraw, super::prof::start(), 0);
            return;
        }
        if self.draw_blend().is_none() {
            self.a8_refused_draws += 1;
            return;
        }
        #[cfg(test)]
        self.test_mesh
            .push([amplification, x, y, z, buffer, offset]);
        self.sync(false);
        self.tx.push(&Ext::DispatchMesh {
            amplification,
            x,
            y,
            z,
            buffer,
            offset,
        });
    }

    // ------------------------------------------------------------ submission

    /// Whether the consumer executes protocol 1.4 `BufferMemory` (a 1.3 winemagic skips
    /// it as unknown and would draw stale contents).
    pub fn supports_buffer_memory(&self) -> bool {
        self.tx.prod.consumer_minor() >= 4
    }

    /// Buffer `id`'s contents now live at `mem` (see [`Ext::BufferMemory`]).
    pub fn buffer_memory(&mut self, id: u32, mem: &Mapping) {
        self.materialize(id);
        self.tx.push(&Ext::BufferMemory {
            buffer: id,
            addr: mem.as_ptr() as u64,
            len: mem.len() as u64,
        });
    }

    /// Buffer `id`'s contents now live at `addr..addr + len` (producer memory the caller
    /// keeps, page-aligned, covering the buffer; see [`Ext::BufferMemory`]). Direct3D 12
    /// upload and readback buffers: a range of a heap's memory.
    pub fn buffer_memory_at(&mut self, id: u32, addr: u64, len: u64) {
        self.materialize(id);
        self.tx.push(&Ext::BufferMemory {
            buffer: id,
            addr,
            len,
        });
    }

    /// Frees `mem` once all work recorded so far has completed on the GPU. With
    /// `VMMATE_D3D11_RETIRE2=1`, more than [`crate::retire2::RETIRE_BUDGET`] retired behind
    /// the fence not submitted yet submits it (nothing else could free that memory before the
    /// app's next submission), retired memory whose fence completed is freed here, and past
    /// [`crate::retire2::RETIRE_CAP`] it waits for the oldest retired fences until no more than
    /// the budget is left (only a GPU far behind gets there: the wait is off the common path;
    /// after a failed wait it waits again only once a fence completed).
    pub fn retire_memory(&mut self, mem: Mapping) {
        let fence = self.work_fence();
        let len = mem.len();
        self.retired_bytes += len;
        crate::retire2::add(crate::retire2::Kind::Retired, len);
        self.retired.push((fence, mem));
        if !self.retire2 {
            return;
        }
        if fence > self.fence {
            self.unsubmitted_bytes += len;
        }
        if crate::retire2::retire_flush_due(true, self.unsubmitted_bytes, fence, self.fence) {
            self.retire_flushes += 1;
            self.flush();
        }
        // fences only grow along `retired`: its first entry is the first to complete
        if self
            .retired
            .first()
            .is_some_and(|&(f, _)| f <= self.tx.prod.completed_fence())
        {
            self.free_retired();
        }
        if !crate::retire2::retire_cap_wait_due(
            true,
            self.retired_bytes,
            self.tx.prod.completed_fence(),
            self.retire_cap_stalled,
        ) {
            return;
        }
        self.retire_cap_stalled = None;
        while crate::retire2::retire_cap_wait_more(self.retired_bytes)
            && let Some(&(oldest, _)) = self.retired.first()
        {
            self.retire_cap_waits += 1;
            self.submit_through(oldest);
            // frees everything up to `oldest` (wait_fence under the switch)
            if !self.wait_fence_for(oldest, crate::bstats::col::FW_RETIRE_NS) {
                self.retire_cap_stalled = Some(self.tx.prod.completed_fence());
                break;
            }
        }
    }

    fn free_retired(&mut self) {
        if self.retired.is_empty() {
            return;
        }
        let done = self.tx.prod.completed_fence();
        let mut freed = 0;
        self.retired.retain(|(f, m)| {
            let keep = *f > done;
            if !keep {
                freed += m.len();
                crate::retire2::sub(crate::retire2::Kind::Retired, m.len());
            }
            keep
        });
        self.retired_bytes -= freed;
    }

    /// Blocks until fence `value` (from [`Recorder::work_fence`]) has completed,
    /// submitting it first if needed.
    pub fn wait_completed(&mut self, value: u64) -> bool {
        self.submit_through(value);
        self.wait_fence(value)
    }

    /// [`Self::wait_completed`], its wait timed into boundary counter column `cause` (a
    /// `bstats::col::FW_*_NS`).
    pub fn wait_completed_for(&mut self, value: u64, cause: usize) -> bool {
        self.submit_through_for(value, crate::bstats::submit_cause_of_wait(cause));
        self.wait_fence_for(value, cause)
    }

    /// [`Self::wait_completed_for`] for a dynamic buffer's DISCARD that found no free region,
    /// counted as `DYN_WAIT_UNSUB` when `value` is not submitted yet (the wait flushes
    /// mid-frame first) or `DYN_WAIT_SUB`.
    pub fn wait_dyn_for(&mut self, value: u64, cause: usize) -> bool {
        crate::bstats::add(
            if value > self.fence {
                crate::bstats::col::DYN_WAIT_UNSUB
            } else {
                crate::bstats::col::DYN_WAIT_SUB
            },
            1,
        );
        self.wait_completed_for(value, cause)
    }

    /// [`Self::submit_fence`] counted under `cause`, keeping the cause already set for the
    /// caller's own submission (a heap-full submit inside a Present stays out of
    /// `submit_present`, and the Present's submit stays in it).
    fn submit_fence_for(&mut self, cause: usize) {
        let pending = std::mem::replace(&mut self.submit_cause, cause);
        self.submit_fence();
        self.submit_cause = pending;
    }

    /// Emits a fence (outside any pass), marks the heap, commits and kicks.
    fn submit_fence(&mut self) {
        crate::bstats::add(
            std::mem::replace(&mut self.submit_cause, crate::bstats::col::SUBMIT_OTHER),
            1,
        );
        self.free_retired();
        self.unsubmitted_bytes = 0;
        self.fence += 1;
        self.tx.push(&Cmd::Fence { value: self.fence });
        self.fenced_commands = self.tx.commands;
        self.heap.mark(self.fence);
        self.tx.commit_kick();
        self.submitted
            .store(self.fence, std::sync::atomic::Ordering::Release);
    }

    /// The fence whose completion means all work recorded so far is done (D3D11 event
    /// queries, `EnqueueSetEvent`): the last one submitted if nothing was recorded after
    /// it, else the next (the one [`Recorder::submit_through`] or any flush emits).
    pub fn work_fence(&self) -> u64 {
        let unfenced = self.tx.commands != self.fenced_commands
            || self.in_pass
            || self.clear_color.iter().any(Option::is_some)
            || self.clear_depth.is_some()
            || self.clear_stencil.is_some();
        self.fence + u64::from(unfenced)
    }

    /// The last fence submitted to the executor (a wait for anything up to it ends).
    pub fn submitted_fence(&self) -> u64 {
        self.fence
    }

    /// A render pass is open: a flush now ends it.
    pub fn in_pass(&self) -> bool {
        self.in_pass
    }

    /// Makes sure fence `value` (from [`Recorder::work_fence`]) has been submitted:
    /// flushes if it has not.
    pub fn submit_through(&mut self, value: u64) {
        if self.fence < value {
            self.flush();
        }
    }

    /// [`Self::submit_through`], a submission it makes counted under `cause` (a
    /// `bstats::col::SUBMIT_*` column); returns whether it submitted.
    pub fn submit_through_for(&mut self, value: u64, cause: usize) -> bool {
        let submit = self.fence < value;
        if submit {
            self.submit_cause = cause;
            self.flush();
        }
        submit
    }

    /// The app's `ID3D11DeviceContext::Flush`: a hint to start the GPU early, taken only
    /// for a sizeable batch ([`FLUSH_HINT_MIN_COMMANDS`] commands since the last kick).
    /// A smaller one waits for the next submission (Present, a query, a readback, ...):
    /// each Metal command buffer costs ~0.2-0.3 ms of CPU (submission and completion
    /// threads, x86_64 under Rosetta and arm64 alike, `bench_commit_costs` in
    /// vmmate-gpu), while starting a handful of commands a few ms earlier gains nothing.
    /// OBS flushes its canvas (a clear) and then presents the preview: two command
    /// buffers per frame become one. Nothing the app can observe
    /// changes: every way to wait for GPU work submits first ([`Recorder::submit_through`],
    /// readbacks, fences, Present).
    pub fn flush_hint(&mut self) {
        if self.tx.commands - self.tx.kicked_commands >= FLUSH_HINT_MIN_COMMANDS {
            self.submit_cause = crate::bstats::col::SUBMIT_FLUSH;
            self.flush();
        } else {
            super::prof::done(super::prof::Ev::DeferredFlush, super::prof::start(), 0);
        }
    }

    /// Flush: pending clears go out, the pass ends, everything is submitted.
    pub fn flush(&mut self) {
        self.flush_clears();
        if crate::bstats::splits_pass(self.submit_cause) {
            self.split_pass();
        }
        self.end_pass();
        self.submit_fence();
    }

    /// Present `texture` (the swap chain's back buffer) into window `hwnd`.
    pub fn present(&mut self, texture: u32, hwnd: u64, sync_interval: u32, flags: u32) {
        self.present_region(texture, hwnd, sync_interval, flags, None);
    }

    /// [`Recorder::present`] that changed only `region` (left, top, right, bottom; see
    /// [`dirty_bounds`]) since the previous Present of this swap chain: sent as the
    /// protocol 1.2 `PresentRegion` hint right before the Present.
    pub fn present_region(
        &mut self,
        texture: u32,
        hwnd: u64,
        sync_interval: u32,
        flags: u32,
        region: Option<[u32; 4]>,
    ) {
        self.submit_cause = crate::bstats::col::SUBMIT_PRESENT;
        self.flush_clears();
        self.end_pass();
        if let Some([left, top, right, bottom]) = region {
            self.tx.push(&Ext::PresentRegion {
                left,
                top,
                right,
                bottom,
            });
        }
        self.tx.push(&Cmd::Present {
            texture,
            hwnd,
            sync_interval,
            flags,
        });
        self.tx.present_hwnd = hwnd;
        self.submit_fence();
        self.readback_due = 0;
        self.readback_flushes_frame = 0;
        if self.tx.asynk.is_some() {
            // Frame latency: the app runs at most `frames_in_flight` frames ahead of the
            // GPU (what DXGI's maximum frame latency bounds on Windows).
            self.presents.push_back(self.fence);
            let done = self.tx.prod.completed_fence();
            while self.presents.front().is_some_and(|&f| f <= done) {
                self.presents.pop_front();
            }
            let timer = (self.time_present_waits
                && self.presents.len() > self.frames_in_flight as usize)
                .then(std::time::Instant::now);
            while self.presents.len() > self.frames_in_flight as usize {
                let Some(oldest) = self.presents.pop_front() else {
                    break;
                };
                self.wait_completed_after(oldest, crate::bstats::col::FW_PRESENT_NS);
            }
            if let Some(t) = timer {
                self.present_wait_ns = t.elapsed().as_nanos() as u64;
            }
        }
    }

    /// The fence the next [`Recorder::present_region`] would wait on for the frame latency
    /// (`frames_in_flight` as set now), None when it would not wait: no asynchronous executor, or
    /// fewer frames in flight. A caller that must not block (the WoW64 native front) waits
    /// for it first; the Present recorded afterwards then finds that frame completed.
    pub fn next_present_wait(&self) -> Option<u64> {
        self.tx.asynk.as_ref()?;
        let done = self.tx.prod.completed_fence();
        let pending: Vec<u64> = self
            .presents
            .iter()
            .copied()
            .filter(|&f| f > done)
            .collect();
        let keep = self.frames_in_flight as usize;
        (pending.len() >= keep).then(|| pending[pending.len() - keep])
    }

    /// Time the frame-latency wait of the Presents recorded from now on (PC1: the swap chain
    /// passes `crate::pwait::on()`; off, no clock is read).
    pub fn time_present_waits(&mut self, on: bool) {
        self.time_present_waits = on;
    }

    /// The frame-latency wait of the Present recorded last (ns, 0: none or not timed), once.
    pub fn take_present_wait_ns(&mut self) -> u64 {
        std::mem::take(&mut self.present_wait_ns)
    }

    /// The command stream is broken or the executor is gone: nothing recorded is read any more,
    /// and waits fail at once.
    pub fn stream_broken(&self) -> bool {
        self.tx.broken || self.tx.gone
    }

    /// Last fence value the consumer reported complete.
    pub fn completed_fence(&self) -> u64 {
        self.tx.prod.completed_fence()
    }

    /// The executor removed the device (`VMMATE_GPU_REMOVE_LATCH`, vmmate-gpu): it runs no more
    /// draws or dispatches, so the API reports the device removed.
    pub fn gpu_removed(&self) -> bool {
        self.tx.prod.gpu_removed()
    }

    /// The consumer's progress word, readable without this recorder's lock
    /// ([`vmmate_gpucmd::ProgressCell`]).
    ///
    /// # Safety
    /// The cell must not outlive this recorder (which owns the ring mapping).
    pub unsafe fn progress_cell(&self) -> vmmate_gpucmd::ProgressCell {
        // SAFETY: forwarded: the ring mapping lives as long as this recorder.
        unsafe { self.tx.prod.progress_cell() }
    }

    /// The consumer's completed-fence word, readable without this recorder's lock (one
    /// Acquire load: D3D11 event-query polls, `VMMATE_D3D11_QUERIES=1`).
    ///
    /// # Safety
    /// The cell must not outlive this recorder (which owns the ring mapping).
    pub unsafe fn completed_cell(&self) -> vmmate_gpucmd::FenceCell {
        // SAFETY: forwarded: the ring mapping lives as long as this recorder.
        unsafe { self.tx.prod.fence_cell() }
    }

    /// The last fence submitted ([`Recorder::submitted_fence`]), shared: a reader that finds
    /// a fence submitted needs no lock and no flush to see it complete.
    pub fn submitted_cell(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        self.submitted.clone()
    }

    /// Pipeline-statistics totals so far ([`crate::pipestats`]); the first call starts the
    /// counting (draws and dispatches before it are not counted, as no query was open).
    pub fn pipe_stats(&mut self) -> crate::pipestats::PipeStats {
        **self.pipe_stats.get_or_insert_with(Default::default)
    }

    /// A PIPELINE_STATISTICS query's Begin on this recorder ([`Recorder::stats_queries_open`]).
    pub fn stats_query_opened(&mut self) {
        self.stats_open = self.stats_open.saturating_add(1);
    }

    /// That query's End, or its release while open.
    pub fn stats_query_closed(&mut self) {
        self.stats_open = self.stats_open.saturating_sub(1);
    }

    /// Whether a PIPELINE_STATISTICS query is open here. Its result must count every draw, and
    /// an indirect draw on the GPU route has its counts in GPU memory only ([`Self::count_draw`]
    /// never sees them), so COM reads the arguments back while one is open.
    pub fn stats_queries_open(&self) -> bool {
        self.stats_open != 0
    }

    /// The pipeline-statistics shape of shader object `id` ([`crate::pipestats::shape_of`], parsed by
    /// the caller before it takes this recorder's lock); kept only while the switch is on.
    pub fn note_shape(&mut self, id: u32, shape: Option<crate::pipestats::StageShape>) {
        if let (Some(m), Some(shape)) = (self.stage_shapes.as_mut(), shape) {
            m.insert(id, shape);
        }
    }

    /// Counts one draw that runs into the pipeline statistics, once they are counted.
    fn count_draw(&mut self, count: u32, instances: u32) {
        let Some(s) = self.pipe_stats.as_deref_mut() else {
            return;
        };
        let shape = (self.b.gs != 0)
            .then(|| self.stage_shapes.as_ref()?.get(&self.b.gs).copied())
            .flatten();
        s.add_draw(&crate::pipestats::DrawShape {
            count,
            instances,
            topology: self.b.pso.topology,
            gs: shape.and_then(|g| g.gs),
            hull: self.b.tess.0 != 0,
            rasterize: shape.is_none_or(|g| g.rasterize),
        });
    }

    /// The statistics switch for this recorder's shader shapes (tests).
    #[cfg(test)]
    pub(crate) fn set_queries(&mut self, on: bool) {
        self.stage_shapes = on.then(Default::default);
    }
}

/// What the recorder needs of a stream-output object to count its statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoInfo {
    /// Primitives per geometry shader invocation, when fixed (`gs::fixed_primitives`).
    pub fixed: Option<u32>,
    /// Vertices per output primitive (0: the draw's topology decides, a vertex shader).
    pub vpp: u32,
    /// Geometry shader instances.
    pub instances: u32,
    /// Bytes per vertex of each target (resolved: the declaration's size when 0 given).
    pub strides: [u32; 4],
    /// Bit n: the declaration writes target n.
    pub used: u8,
}

/// A DispatchMesh's [x, y, z, buffer, offset] as `Ext::DispatchMesh` takes it: the grid, or
/// (0, 0, 0) and a non-zero buffer with a 4-aligned offset for an indirect one. None for what
/// draws nothing: a grid D3D12 does not run (a zero dimension, one past 65535, a product past
/// 2^22) or an indirect one without a buffer or unaligned.
pub(crate) fn mesh_grid(grid: [u32; 3], indirect: Option<(u32, u32)>) -> Option<[u32; 5]> {
    if let Some((b, o)) = indirect {
        return (b != 0 && o.is_multiple_of(4)).then_some([0, 0, 0, b, o]);
    }
    let [x, y, z] = grid;
    let max = limits::MESH_GROUPS;
    if [x, y, z].iter().any(|&n| n == 0 || n > max) {
        return None;
    }
    // (each at most 65535: the product fits in 64 bits)
    let n = u64::from(x) * u64::from(y) * u64::from(z);
    (n <= limits::MESH_GRID).then_some([x, y, z, 0, 0])
}

// ---------------------------------------------------------------- occlusion queries

/// Occlusion queries counted by the GPU (docs/designs/gpu-occlusion.md):
/// the producer's result cells (`Ext::Occlusion`).
pub struct OcclCells {
    mem: Mapping,
    alloc: vmmate_gpucmd::occlusion::CellAlloc,
}

/// `VMMATE_GPU_OCCLUSION`: counts occlusion queries on the GPU unless it is `0` (on by default
/// since the all-on build; 2 picks the executor's per-encoder fallback); `0` answers "visible".
pub fn occlusion_switch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_OCCLUSION").ok().as_deref())
    })
}

impl Recorder {
    /// Whether occlusion queries are counted: the switch, and a consumer that knows
    /// `Ext::Occlusion` (`vmmate_gpucmd::MINOR_OCCLUSION`; the GPU process advertises less,
    /// as producer memory is out of its reach).
    pub fn occlusion_counts(&self) -> bool {
        self.occl_on && self.tx.prod.consumer_minor() >= self.occl_minor
    }

    /// `count` consecutive result cells (None: not counted, or no room). The first call
    /// registers the stream's cell region, `alloc(len)`: zeroed memory aligned to
    /// `BUFFER_MEMORY_ALIGN` that the consumer can reach, kept for the recorder's life.
    pub fn occlusion_alloc(
        &mut self,
        count: u32,
        alloc: impl FnOnce(usize) -> Option<Mapping>,
    ) -> Option<u32> {
        use vmmate_gpucmd::occlusion::{CellAlloc, MAX_CELL_BYTES, Occlusion};
        if !self.occlusion_counts() {
            return None;
        }
        if self.occl.is_none() {
            let len = MAX_CELL_BYTES as usize;
            let mem = alloc(len).filter(|m| {
                m.len() >= len
                    && (m.as_ptr() as u64).is_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN)
            })?;
            self.tx.push(&Ext::Occlusion(Occlusion::Cells {
                addr: mem.as_ptr() as u64,
                len: len as u64,
            }));
            self.occl = Some(OcclCells {
                mem,
                alloc: CellAlloc::new((len / 8) as u32),
            });
        }
        let completed = self.completed_fence();
        let o = self.occl.as_mut()?;
        let Some(first) = o.alloc.alloc(count, completed) else {
            self.occl_alloc_misses += 1;
            return None;
        };
        // "visible" (1: right for binary and counting queries) until a GPU sum overwrites
        // it, so an executor that refused or failed a query never leaves a 0 ("hidden").
        // Written once here: no GPU write is pending on cells handed out (freed cells wait
        // for their fence), whereas a D3D12 Begin replays while an earlier frame's sum and
        // resolve of the same cell may still be queued.
        let base = o.mem.as_ptr().cast::<u64>();
        for c in first..first.saturating_add(count) {
            if (c as usize + 1) * 8 <= o.mem.len() {
                // SAFETY: an 8-aligned cell inside the region this recorder owns.
                unsafe { std::ptr::write_volatile(base.add(c as usize), 1) };
            }
        }
        Some(first)
    }

    /// Gives back cells from [`Recorder::occlusion_alloc`] once the work recorded so far
    /// completed (a sum the GPU still owes them never lands in a reused cell).
    pub fn occlusion_free(&mut self, first: u32, count: u32) {
        let fence = self.work_fence();
        if let Some(o) = self.occl.as_mut() {
            o.alloc.free(first, count, fence);
        }
    }

    /// Draws from here on count samples into `cell` until its End.
    pub fn occlusion_begin(&mut self, cell: u32, binary: bool) {
        use vmmate_gpucmd::occlusion::Occlusion;
        self.tx
            .push(&Ext::Occlusion(Occlusion::Begin { cell, binary }));
    }

    /// The query of `cell` stops counting; [`Recorder::work_fence`] read after this covers
    /// its sum.
    pub fn occlusion_end(&mut self, cell: u32) {
        use vmmate_gpucmd::occlusion::Occlusion;
        self.tx.push(&Ext::Occlusion(Occlusion::End { cell }));
    }

    /// A D3D11/D3D9 query's cell reads "visible" again until the sum of the issue being
    /// begun overwrites it (a re-Begin abandons the previous issue, so no result of it is
    /// still wanted; D3D12 heaps never call this: their Begin replays while earlier frames'
    /// resolves of the cell may be queued).
    pub fn occlusion_mark_visible(&mut self, cell: u32, binary: bool) {
        use vmmate_gpucmd::occlusion::VISIBLE;
        if let Some(addr) = self.occlusion_cell_addr(cell) {
            // SAFETY: an 8-aligned cell inside the region this recorder owns.
            unsafe { std::ptr::write_volatile(addr as *mut u64, if binary { 1 } else { VISIBLE }) };
        }
    }

    /// `count` cells from `first` into `dst` on the GPU, in stream order (D3D12
    /// ResolveQueryData).
    pub fn occlusion_copy(&mut self, first: u32, count: u32, dst: vmmate_gpucmd::occlusion::Dst) {
        use vmmate_gpucmd::occlusion::Occlusion;
        self.transfer(&Ext::Occlusion(Occlusion::Copy { first, count, dst }));
    }

    /// The address of `cell`'s u64 (readable without this recorder's lock: the region lives
    /// as long as the recorder). Read it only after the fence after its End completed.
    pub fn occlusion_cell_addr(&self, cell: u32) -> Option<usize> {
        let o = self.occl.as_ref()?;
        let off = cell as usize * 8;
        // (8-aligned: the region's base is page-aligned)
        (off + 8 <= o.mem.len()).then(|| o.mem.as_ptr() as usize + off)
    }
}
