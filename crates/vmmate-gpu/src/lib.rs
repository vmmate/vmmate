//! vmmate-gpu: the GPU executor (macOS side of M2 step 6). It drains a vmmate-gpucmd
//! [`Consumer`] and runs every D3D11 command on Metal through vmmate-metal:
//!
//! - an object table (`u32` id -> buffer, texture, view, shader, input layout, state desc);
//! - a shader cache by DXBC bytes ([`shader`]) and a pipeline cache by hashed key
//!   ([`pipeline`]), so steady-state frames build nothing;
//! - passes: `BeginPass` opens a render encoder with load/clear actions, draws bind lazily
//!   (dirty bits) and validate every range the GPU would read, `EndPass` ends it;
//! - one command buffer per batch, committed (never waited on) at the end of each drain
//!   and at `Fence`; each commit signals an MTLSharedEvent with the next serial, so
//!   completion is a polled integer (no blocks). `Fence` is reported when the GPU gets
//!   there (see [`Executor::drain`]). `Present` hands the frame to a caller-supplied
//!   [`Sink`]: zero-copy (the GPU copies into the sink's memory, published by a
//!   presenter thread, no wait; see `present`) or, as a fallback, read back as BGRA
//!   after waiting for the GPU;
//! - `UpdateSubresource` never waits for the GPU: with GPU work pending, buffers are
//!   renamed (copy-on-write, so their CPU contents stay authoritative) and textures are
//!   written by a staging buffer + blit ordered with the surrounding draws.
//! - protocol 1.1 ([`vmmate_gpucmd::Ext`], see `transfer`): 1D/3D textures, copies,
//!   resolves, mip generation, and `Readback` into the shared upload heap (which is why
//!   [`Executor::drain_mut`] takes the heap mutably).
//! - protocol 1.3 (see `compute`): compute shaders, dispatches (direct and indirect),
//!   unordered access views of buffers (typed, raw, structured) and textures in the
//!   compute and pixel stages, UAV clears and structure counts, and buffer shader
//!   resource views. Buffers the GPU writes are tracked so CPU readers wait for them.
//!
//! It honours the producer contract in vmmate-d3d's `recorder.rs`: each `BeginPass`
//! starts with nothing bound, id 0 in state/binding fields is the D3D11 default (e.g. the
//! default sampler), and Create/Destroy/UpdateSubresource inside a pass are ordered with
//! the draws around them.
//!
//! The stream is untrusted: unknown ids, wrong kinds, bad ranges and draws without
//! state are errors (counted, reported, the command skipped), never panics or GPU reads
//! out of bounds (except the indexed-draw vertex range; see [`Executor::drain`]).

#![cfg(target_os = "macos")]

mod a8border;
pub mod air;
mod allon;
mod bind;
mod cbbudget;
mod check;
mod compute;
mod cover;
pub use cover::{CoverMode, CoverReject, CoverStats};
#[allow(
    dead_code,
    reason = "the native D3D12 encoding core is wired into the Ext handling"
)]
mod d12n;

/// cargo-fuzz entry (fuzz/fuzz_targets/cmd12_ahead.rs): the encode-ahead oracle on arbitrary
/// Cmd12 arenas.
#[cfg(fuzzing)]
pub fn fuzz_d12n_ahead(data: &[u8]) {
    d12n::fuzz::ahead_twin(data)
}
mod dheap;
mod drawcost;
mod dump;
mod encode;
mod exec;
mod feed;
mod fences;
mod fgstage;
pub mod formats;
pub mod ftrace;
mod guestfs;
mod hazard;
mod hdr;
mod interp;
mod lanes;
mod lookahead;
mod loophits;
mod mesh12;
mod occlusion;
mod passes;
mod passtime;
pub mod pipeline;
mod pool;
mod present;
mod prewarm;
mod reap;
mod replay;
mod resume;
mod ring;
pub mod selftest;
pub mod shader;
mod shared;
mod so12;
mod soserial;
mod startup;
mod tbdr;
mod tess;
mod tiled;
mod transfer;
mod tsquery;
mod tsquery_exec;
mod upscale;
mod views;
pub mod vsync;
pub mod warm;

use bind::Bindings;
pub use dump::{
    DumpRequest, read_request as read_dump_request, remove_request as remove_dump_request,
};
pub use feed::{
    FeedWait, FrameOut, LayerFeed, feed_drawables_for, has_layer_feed, layer_feed, open_layer_feed,
    post_external, release_layer_feed,
};
pub use fences::Completed;
pub use hazard::Er2Stats;
pub use interp::{generator_counters, perfmode_counters};
pub use present::{
    Completions, ExternalLayerPresenter, GpuTarget, KeepAlive, MAX_PIECES, MAX_QUEUED, Overlay,
    PresentInfo, Publish, Sink, SurfacePresenter, Target, frame_conversion,
};
pub use resume::Er1Stats;
pub use transfer::{ImportRefusal, surface_import_check};
use vmmate_gpucmd::cmd::{ViewKind, op as cmd_op};
use vmmate_gpucmd::{Any, Consumer, DecodeError, Error, Ext, RingError};

use pipeline::{COLOR_SLOTS, InputLayout, PipelineCache};
use shader::ShaderCache;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use vmmate_metal::{
    ColorTarget, CommandBuffer, DepthStencilDesc, DepthStencilState, DepthTarget, Device, Layers,
    Load, PixelFormat, Pool, Queue, RenderPass, Sampler, SharedEvent, Texture,
};

/// Largest buffer / texture dimension the executor creates (hostile streams cannot make
/// it allocate unbounded GPU memory).
pub const MAX_BUFFER_BYTES: u32 = 1 << 30;
/// CreateBuffer of at most this many bytes takes a recycled MTLBuffer (power-of-two size
/// class, `pool`): small buffers apps create and release every frame.
pub(crate) const POOLED_CREATE_MAX: usize = 256 << 10;
/// Render encoders per command buffer before the executor commits it mid-drain.
const MAX_ENCODERS_PER_BUFFER: u32 = 64;
/// Largest placement heap (protocol 1.12 `CreateHeap`; larger ones get no memory).
pub const MAX_HEAP_BYTES: u64 = 8 << 30;
/// Live placement heaps per stream; more get no memory (their resources their own storage).
pub const MAX_HEAPS: u64 = 4096;
/// Live placement heap bytes per stream, at most this share of the device's
/// `recommendedMaxWorkingSetSize` (1/2): more get no memory.
pub const HEAP_WORKING_SET_SHARE: u64 = 2;
pub const MAX_TEXTURE_DIM: u32 = 16384;

/// Why a command failed. Every variant names the opcode it came from.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecError {
    /// Framing broke: the executor has stopped (the ring must be reset).
    Ring(RingError),
    /// One record was malformed and skipped.
    Decode(DecodeError),
    UnknownId {
        op: u16,
        id: u32,
    },
    WrongKind {
        op: u16,
        id: u32,
        expected: &'static str,
    },
    DuplicateId {
        op: u16,
        id: u32,
    },
    BadValue {
        op: u16,
        what: &'static str,
    },
    /// A DXGI_FORMAT (number) with no Metal mapping yet.
    UnsupportedFormat {
        op: u16,
        format: u32,
    },
    Unsupported {
        op: u16,
        what: &'static str,
    },
    Shader {
        id: u32,
        msg: String,
    },
    Pipeline(String),
    Metal {
        op: u16,
        msg: String,
    },
    /// A pass command outside BeginPass/EndPass.
    NoPass {
        op: u16,
    },
    /// A draw before any successful SetState.
    NoState {
        op: u16,
    },
    /// A draw reads a slot nothing is bound to (`what`: "vertex buffer", "constant
    /// buffer", "texture", "index buffer").
    Unbound {
        op: u16,
        what: &'static str,
        slot: u32,
    },
    /// A draw would read past the end of a bound buffer.
    OutOfRange {
        op: u16,
        what: &'static str,
        slot: u32,
    },
}

impl ExecError {
    /// Variant names, indexed by [`ExecError::kind`] (the stats line's `err.<Kind>` keys).
    pub const KINDS: [&'static str; 15] = [
        "Ring",
        "Decode",
        "UnknownId",
        "WrongKind",
        "DuplicateId",
        "BadValue",
        "UnsupportedFormat",
        "Unsupported",
        "Shader",
        "Pipeline",
        "Metal",
        "NoPass",
        "NoState",
        "Unbound",
        "OutOfRange",
    ];

    pub const METAL_KIND: usize = 10;

    /// This error's index in [`ExecError::KINDS`].
    pub fn kind(&self) -> usize {
        match self {
            ExecError::Ring(_) => 0,
            ExecError::Decode(_) => 1,
            ExecError::UnknownId { .. } => 2,
            ExecError::WrongKind { .. } => 3,
            ExecError::DuplicateId { .. } => 4,
            ExecError::BadValue { .. } => 5,
            ExecError::UnsupportedFormat { .. } => 6,
            ExecError::Unsupported { .. } => 7,
            ExecError::Shader { .. } => 8,
            ExecError::Pipeline(_) => 9,
            ExecError::Metal { .. } => 10,
            ExecError::NoPass { .. } => 11,
            ExecError::NoState { .. } => 12,
            ExecError::Unbound { .. } => 13,
            ExecError::OutOfRange { .. } => 14,
        }
    }
}

/// The completeness counters a stats writer reads without the executor (the stats line, OBS1;
/// vmmate-display `statline`): relaxed atomics, on lines of their own. Totals since attach.
/// The error kinds are bumped at each error; the rest is published by
/// [`Executor::publish_live`] (the end of each drain), so a reader sees at most one drain's lag.
#[repr(align(128))]
#[derive(Default, Debug)]
pub struct LiveCounts {
    pub commands: AtomicU64,
    pub draws: AtomicU64,
    pub presents: AtomicU64,
    pub errors: AtomicU64,
    pub indirect_dropped: AtomicU64,
    pub indirect_splits: AtomicU64,
    pub gpu_hangs: AtomicU64,
    /// Distinct bytecodes whose translation failed (DXBC, DXIL, and the append/consume class
    /// of both).
    pub xlate_fail_dxbc: AtomicU64,
    pub xlate_fail_dxil: AtomicU64,
    pub xlate_fail_append: AtomicU64,
    /// Errors by [`ExecError::kind`].
    pub kinds: [AtomicU64; ExecError::KINDS.len()],
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for ExecError {}

/// Counters (cumulative).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub commands: u64,
    /// All errors (decode + execution + ring).
    pub errors: u64,
    pub decode_errors: u64,
    pub draws: u64,
    /// Draws run as mesh draws (a geometry shader bound).
    pub gs_draws: u64,
    /// Mesh draws that also streamed their output (protocol 1.7).
    pub so_draws: u64,
    /// GPU execution time of completed command buffers (microseconds).
    pub gpu_us: u64,
    /// Draws dropped because their geometry shader failed to create.
    pub gs_dropped: u64,
    /// D3D12 mesh draws (`Ext::DispatchMesh`, `mesh12`); direct grids dropped past Metal's
    /// ceiling (2^21 thread groups); vertex draws dropped because the state's vertex shader
    /// is a mesh shader.
    pub mesh_draws: u64,
    pub mesh_dropped: u64,
    pub mesh_misuse: u64,
    /// Mesh draws over an indirect grid; their grids the clamp kernel zeroed (past D3D's
    /// limits or Metal's 2^21 groups; counted on the GPU, so complete only once the command
    /// buffers are); clamps that ended the pass's render encoder (not hoisted).
    pub mesh_indirect: u64,
    pub mesh_indirect_dropped: u64,
    pub mesh_clamp_splits: u64,
    /// Tessellated draws (protocol 1.20) and their compute pre-passes (each splits the pass).
    pub tess_draws: u64,
    pub tess_prepasses: u64,
    /// Of them, isoline draws (`VMMATE_DXBC_NEXT` on, the default; tess.rs).
    pub tess_isolines: u64,
    /// Draws dropped: tessellation shaders that failed to create, a patch list without
    /// them, or tessellation shaders with another topology.
    pub tess_dropped: u64,
    /// Command buffers committed early by the tessellation scratch budget (tess.rs).
    pub tess_budget_commits: u64,
    /// Scratch ring chunks (and oversized buffers) made for tessellated draws.
    pub tess_scratch_made: u64,
    /// Scratch bytes tessellated draws took from the ring (all draws, 256-aligned parts).
    pub tess_scratch_bytes: u64,
    /// Tessellated draws that waited for the GPU: scratch in flight past tess.rs
    /// `IN_FLIGHT_CAP`.
    pub tess_ring_waits: u64,
    /// Tessellation pre-passes run in the batch's prologue (the render encoder stayed
    /// open: design 12.26).
    pub tess_hoisted: u64,
    /// Tessellation pre-passes that ended the render encoder (hoisting not possible).
    pub tess_splits: u64,
    /// Batches committed at a `BeginPass` predicted to hold tessellated draws (so the pass
    /// starts a batch its pre-passes can be hoisted ahead of).
    pub tess_hoist_commits: u64,
    /// Slots a hoisted pre-pass unbound in the shared prologue encoder (an earlier
    /// pre-pass bound them, this one does not).
    pub tess_unbinds: u64,
    /// Indirect draws (protocol 1.24, `exec/indirect.rs`): validated and drawn on the GPU,
    /// drawn from arguments the executor read (state the GPU route cannot draw, or
    /// `VMMATE_D3D11_GPU_INDIRECT=2`), dropped (a used vertex buffer holds no element, or an
    /// index binding starts at or past its buffer's end with `VMMATE_ROBUST_VERTEX` on);
    /// of the GPU ones, kernels run in the batch's prologue and kernels that split a pass.
    pub indirect_gpu: u64,
    pub indirect_cpu: u64,
    pub indirect_dropped: u64,
    pub indirect_hoisted: u64,
    pub indirect_splits: u64,
    /// GPU-route indirect draws whose pipeline was not built and whose arguments, read on the
    /// CPU, drew nothing: skipped without compiling it (GI1 FFXV); and of those reads, the ones
    /// that waited for a pending GPU write of the argument buffer.
    pub indirect_skipped_uncompiled: u64,
    pub indirect_miss_syncs: u64,
    /// Of those skips, the ones that queued no prewarm build (the prewarm cap is full, or a
    /// tessellation pipeline with `VMMATE_PREWARM_TESS=0`): such a draw reads its arguments
    /// again every frame.
    pub indirect_miss_unqueued: u64,
    /// D3D12 ExecuteIndirect count gates (protocol 1.33): gated indirect draws sent to the
    /// GPU (where the kernel applies the count), and gated draws or dispatches a CPU route
    /// found at or past the count (ran nothing).
    pub indirect_gated: u64,
    pub indirect_gated_out: u64,
    /// D3D12 ExecuteIndirect calls (protocol 1.34, `exec/roots.rs`): call headers run, root
    /// block fills and per-call validation passes dispatched (one per chunk of records each),
    /// and refusals (a buffer range the table could not take, a command that was not its
    /// call's record, a call with root ops while the fill kernel is not built: it ran nothing).
    pub indirect_calls: u64,
    pub indirect_root_fills: u64,
    pub indirect_call_validations: u64,
    pub indirect_roots_refused: u64,
    /// 1 when the root fill kernel did not build at start (the GPU hello then lacks
    /// `INDIRECT_ROOTS` and producers take the CPU route).
    pub indirect_root_fill_failed: u64,
    /// Fills with a root CBV while a buffer range the producer sent was refused (its root CBVs
    /// read zeros): 0 unless the producer's mirror of the table is wrong.
    pub indirect_root_fills_incomplete: u64,
    /// Boundary counters of the root CBV address table: buffer ranges registered
    /// now (a gauge, at most `vmmate_gpucmd::roots::MAX_ENTRIES`), buffers made resident by
    /// fills (summed: per fill = this / `indirect_root_fills`), and tables built (once per
    /// fill after a registered buffer came, went or was renamed).
    pub indirect_root_buffers: u64,
    pub indirect_root_fill_buffers: u64,
    pub indirect_root_tables: u64,
    /// Buffers the pool could not recycle at their destruction or rename because they were
    /// pinned (placed, counter or other pins): what pins cost in fresh allocations.
    pub buffer_pin_refusals: u64,
    /// GPU-route indirect draws and dispatches whose argument, index or count buffer is
    /// placed in a heap (protocol 1.12).
    pub indirect_placed: u64,
    /// D3D12 ExecuteIndirect commands over their work cap that ran nothing (GPU kernels and
    /// the executor's CPU routes; logged once).
    pub indirect_work_dropped: u64,
    /// Hangs latched: two bounded GPU waits ([`fences::GPU_WAIT`]) timed out with nothing
    /// completed in between. Later waits then do not block until the GPU makes progress.
    pub gpu_hangs: u64,
    /// The host-wide GS/stream-output token (`VMMATE_GPU_SO_SERIAL=1`, `soserial`; all 0 with
    /// the switch off): marked commits that asked for it; of them, claims that waited for
    /// another holder, the microseconds marked commits waited (timeouts included), claims
    /// taken over from a holder that was gone or whose lease had ended, commits made
    /// unserialised after the wait budget, and commits made unserialised in a bypass (after 3
    /// timeouts in 10 s, for 60 s).
    pub so_serial_commits: u64,
    pub so_serial_waits: u64,
    pub so_serial_wait_us: u64,
    pub so_serial_takeovers: u64,
    pub so_serial_timeout: u64,
    pub so_serial_bypass: u64,
    pub passes: u64,
    pub presents: u64,
    /// Presents copied by the GPU straight into the sink's memory (no wait, no readback).
    pub zero_copy_presents: u64,
    /// Presents drawn into a window's CAMetalLayer ([`Target::Layer`]).
    pub layer_presents: u64,
    /// ... of them copied on the copy queue, after the frame (the app's fences do not
    /// wait for the copy).
    pub layer_copies_queued: u64,
    /// ... of them posted without a copy (`VMMATE_PRESENT_ZEROCOPY`, default on, present.rs `ZeroCopy`),
    /// and of those the ones whose next back buffer still had a feed draw to wait for (on the
    /// GPU, or on the CPU without the bounded GPU wait).
    pub layer_zero_copies: u64,
    pub layer_zero_copy_waits: u64,
    /// ... of the zero-copy ones, those drawn into the drawable in the frame's own command buffer
    /// (`VMMATE_PRESENT_INCB`, default on, docs/designs/present-incb.md), and those that found no
    /// spare drawable fitting the image (posted to the feed thread instead).
    pub layer_incb_presents: u64,
    pub layer_incb_misses: u64,
    /// Layer Presents dropped: no drawable became free within the layer's timeout.
    pub layer_dropped: u64,
    /// Pixels those Presents copied (a dirty-region Present copies only its region).
    pub zero_copy_pixels: u64,
    /// Zero-copy Presents that copied less than the whole image (dirty region).
    pub region_presents: u64,
    /// Frame copy queue (FQ1, `VMMATE_FRAME_COPY_QUEUE=1`): zero-copy Presents whose gated
    /// copy ran on the copy queue from a snapshot; snapshot writes that had to wait on the GPU
    /// for an earlier copy (0 while the Present throttle holds); Presents that stayed on the
    /// old route because the bounded GPU wait does not exist, or because they are staged.
    pub fq_copies: u64,
    pub fq_render_waits: u64,
    pub fq_fallback_no_bounded_wait: u64,
    pub fq_fallback_staged: u64,
    /// ... and Presents that stayed on the old route because the GPU is known hung or the
    /// executor stopped (no boundary column).
    pub fq_fallback_hung: u64,
    pub fences: u64,
    pub command_buffers: u64,
    /// Commit-and-wait points forced by CPU uploads into resources with GPU work pending.
    pub sync_uploads: u64,
    /// Buffer updates with GPU work pending, done by renaming (copy-on-write).
    pub renamed_buffers: u64,
    /// Placement heaps made (protocol 1.12), resources placed in them, and resources meant
    /// for one that got storage of their own (Metal's size or alignment did not fit).
    pub placement_heaps: u64,
    pub placed_resources: u64,
    pub unplaced_resources: u64,
    /// Of those, textures placed at 4 KiB (D3D12's small resources, VMMATE_D3D12_NYI2): placed
    /// in the heap, and given storage of their own (each logged, `small_unplaced` in exec.rs).
    pub small_placed: u64,
    pub small_unplaced: u64,
    /// Texture updates with GPU work pending, done by staging buffer + blit.
    pub blit_uploads: u64,
    /// Readback commands executed (each waits for the GPU unless it reads a buffer).
    pub readbacks: u64,
    /// Of those, `ReadbackMemory` (1.5): copied by the GPU into producer memory, no wait.
    pub async_readbacks: u64,
    /// `CopyBufferToTexture` (1.16) blits: buffer rows into a texture on the GPU.
    pub buffer_texture_copies: u64,
    /// Renames and staging buffers served by recycled MTLBuffers (no allocation).
    pub buffer_reuses: u64,
    /// CreateBuffer served by the pool's size classes (fresh or recycled MTLBuffer).
    pub pooled_creates: u64,
    /// Textures recreated with pixel-format-view usage on their first view in another
    /// format or with a swizzle (textures start without it: it disables Metal's lossless
    /// compression, which costs ~8% of a 1280x720 Present on M2).
    pub texture_upgrades: u64,
    /// Textures recreated without GPU-optimised contents after their `HOT_CPU_UPLOADS`th
    /// whole-texture CPU upload (perf-quickwins: no lossless compression on the CPU).
    pub texture_linear_flips: u64,
    /// Redundant RTV/DSV clears dropped (`VMMATE_GPU_CLEAR_ELIDE=1`).
    pub elided_clears: u64,
    pub shaders_compiled: u64,
    pub shader_cache_hits: u64,
    /// Command buffers committed early because of the work budget (`cbbudget`).
    pub cb_budget_splits: u64,
    /// Cumulative DXBC -> MSL translation and MSL compile (newLibraryWithSource) time.
    pub shader_translate_us: u64,
    pub shader_compile_us: u64,
    /// Compute shaders built from AIR (`VMMATE_AIR`, `air`; process-wide): pipelines, their
    /// translate + load + pipeline microseconds, the estimated microseconds saved against the
    /// mean MSL compute build, fallbacks to MSL (by reason: `air::fallback_reasons`), libraries
    /// Metal refused, and the self-test (0 not run, 1 passed, 2 failed: AIR off; 3 passed, then AIR
    /// went off after a compiler-service interruption).
    pub air_libs: u64,
    pub air_lib_us: u64,
    pub air_saved_us: u64,
    pub air_fallbacks: u64,
    pub air_load_failures: u64,
    pub air_selftest: u64,
    /// Translation off the executor thread and the disk cache (`VMMATE_XLATE_POOL` /
    /// `_CACHE`; process-wide, vmmate-xlate `COUNTERS`): jobs on the pool, run inline (pool
    /// full), queued ones the executor ran itself, waits for a running one and their time, waits
    /// past the budget, cache hits, misses, refused files and writes.
    pub xlate_jobs: u64,
    pub xlate_inline: u64,
    pub xlate_stolen: u64,
    pub xlate_waits: u64,
    pub xlate_wait_us: u64,
    pub xlate_timeouts: u64,
    pub xlate_cache_hits: u64,
    pub xlate_cache_misses: u64,
    pub xlate_cache_bad: u64,
    pub xlate_cache_writes: u64,
    /// Cache puts dropped by a full writer queue (`VMMATE_XLATE_PUT_ASYNC=1`).
    pub xlate_cache_write_drops: u64,
    /// Pipeline builds, including waits for their shaders to compile.
    pub pipeline_build_us: u64,
    pub pipelines_built: u64,
    pub pipeline_cache_hits: u64,
    /// 16-bit index buffers copied to a 4-aligned twin (draws at 2-aligned offsets; with the
    /// upload ring, draw ranges copied to it).
    pub index_realigns: u64,
    /// Bytes of draw ranges the upload ring took for realigned draws.
    pub index_realign_bytes: u64,
    /// MTLBuffers made in this process (vmmate-metal's counter; all executors).
    pub buffers_created: u64,
    /// Vertex buffer repacks (strides not a multiple of 4; FC1 Part 2).
    pub restrides: bind::RestrideCounts,
    /// Bytes the upload ring handed out, and chunks it made (`VMMATE_EXEC_UPLOAD_RING`).
    pub upload_ring_bytes: u64,
    pub upload_ring_chunks: u64,
    /// Draws that waited for the GPU because the upload ring was past its budget.
    pub upload_ring_waits: u64,
    /// Of those, waits the GPU did not finish in time (the draw went on; the ring grew).
    pub upload_ring_wait_timeouts: u64,
    /// Bytes buffer and texture updates carried, and bytes the executor copied on the CPU
    /// to apply them (staging, renames, direct writes). Counted with
    /// `VMMATE_EXEC_UPLOAD_ZC` on or off.
    pub update_bytes: u64,
    pub update_cpu_copy_bytes: u64,
    /// `VMMATE_EXEC_UPLOAD_ZC`: updates blitted straight from the upload heap (and their
    /// bytes), partial updates applied by a blit instead of a rename, failures to wrap the
    /// heap (the executor then stays on the copying path), and detaches whose wait for the
    /// heap's last GPU reader timed out.
    pub zc_heap_blits: u64,
    pub zc_heap_blit_bytes: u64,
    pub zc_partial_blits: u64,
    pub zc_wrap_failures: u64,
    pub zc_detach_timeouts: u64,
    /// Zero-copy turned off by a suspected GPU miss (`note_hang`: one bounded wait timed
    /// out), and the executor's command count when it was (0: never).
    pub zc_hang_disables: u64,
    pub zc_disabled_at: u64,
    /// Compute dispatches encoded (direct and indirect).
    pub dispatches: u64,
    /// ClearUnorderedAccessView* executed.
    pub uav_clears: u64,
    /// Bytes of buffer UAVs those clears filled.
    pub uav_clear_bytes: u64,
    /// Waits for the GPU before the CPU read a buffer the GPU had written (index-range
    /// checks, buffer copies and readbacks of UAV-written buffers).
    pub gpu_write_syncs: u64,
    /// Buffer updates with GPU work pending done as an ordered blit (buffers with views
    /// or GPU writes are never renamed).
    pub blit_buffer_updates: u64,
    /// Protocol 1.4 `BufferMemory` switches (a dynamic buffer moved to another region of
    /// producer memory: nothing copied).
    pub memory_switches: u64,
    /// `BufferMemory` switches Metal refused (`newBufferWithBytesNoCopy` returned nil: the
    /// buffer kept its previous memory).
    pub memory_nocopy_failed: u64,
    /// Metal library compiles on the executor (and other non-worker threads) and on prewarm
    /// workers, their time in microseconds, and those under 2 ms, served from Metal's cache
    /// (docs/designs/startup-compile.md).
    pub lib_exec: u64,
    pub lib_exec_us: u64,
    pub lib_worker: u64,
    pub lib_worker_us: u64,
    pub lib_fast: u64,
    /// Render encoders opened (passes, their resumptions, out-of-pass clears).
    pub render_encoders: u64,
    /// Occlusion queries: render passes that carried the visibility
    /// buffer, query sums the GPU ran, `Occlusion::Copy` blits (D3D12 resolves).
    pub occl_passes: u64,
    pub occl_sums: u64,
    pub occl_copies: u64,
    /// Render area of the attachment-less (UAV-only) pass encoders opened, in units of
    /// 1024 pixels: the GPU walks every tile of it.
    pub empty_pass_kpixels: u64,
    /// Passes resumed (a new encoder with Load actions) after their encoder ended, by what
    /// ended it: a commit (end of a drain, Fence, Present), a blit (upload or copy), a
    /// compute encoder, or something else (pixel-shader UAV split, out-of-pass clear).
    pub reopen_commit: u64,
    pub reopen_blit: u64,
    pub reopen_compute: u64,
    pub reopen_other: u64,
    /// Out-of-pass ClearRenderTargetView / ClearDepthStencilView (each its own encoder).
    pub clears: u64,
    /// Texture uploads encoded into the batch's prologue (the open pass kept its encoder).
    pub hoisted_uploads: u64,
    /// Passes that continued the previous pass's encoder (same attachments, loads).
    pub merged_passes: u64,
    /// Out-of-pass clears that became a pass's load action.
    pub folded_clears: u64,
    /// Passes with the same attachments as the pass before them (merged or not).
    pub same_target_passes: u64,
    /// Tile traffic (`tbdr`): attachment stores made DontCare (net of those a merged pass
    /// stored again), and loads made DontCare by a discard.
    pub store_skips: u64,
    pub load_skips: u64,
    /// Async compute lanes (`VMMATE_D3D12_ASYNC_COMPUTE=1`, `lanes`): compute segments, lane-1 command
    /// buffers, lane signals and GPU-side waits, segments demoted to the direct queue, dispatches
    /// touching what the other lane used with no fence between (a lower bound: bound views only),
    /// broken lane records, lane-1 GPU time and GPU time both lanes ran at once (microseconds).
    pub lane_segments: u64,
    pub lane_cbs: u64,
    pub lane_signals: u64,
    pub lane_waits: u64,
    pub lane_demotions: u64,
    pub lane_hazards: u64,
    pub lane_errors: u64,
    pub lane_gpu_us: u64,
    pub lane_overlap_us: u64,
    /// Lane bookkeeping steps (dispatches entered in the hazard map, lane-0 buffers timed, and
    /// fences that watched early buffers for lane 1): 0 until the first lane record, so an
    /// executor without a compute queue pays none of it.
    pub lane_tracked: u64,
    /// ResolveSubresources done by the encoder of the pass that rendered the source.
    pub inpass_resolves: u64,
    /// Of those, resolved straight into the app's target (`Ext::ResolveHint`, no copy).
    pub hinted_resolves: u64,
    /// Passes that attached a recently resolved multisampled texture without resolving it
    /// (another attachment set is predicted to precede its ResolveSubresource, `tbdr`).
    pub resolve_skips: u64,
    /// Jobs handed to encoder threads (`encode`).
    pub jobs: u64,
    /// Render passes that failed to open on a job-mode encoder worker thread (`encode`).
    pub worker_failed: u64,
    /// Out-of-pass clears that shared another clear's encoder (`clears` counts encoders).
    pub grouped_clears: u64,
    /// GPU clock keep-alive (`warm`, `VMMATE_GPU_KEEPALIVE`): spins issued, their GPU
    /// time (microseconds), and pauses for a locked or sleeping screen (one per lock).
    pub keepalive_spins: u64,
    pub keepalive_gpu_us: u64,
    pub keepalive_locked_pauses: u64,
    /// ER1 gpu-resume (`VMMATE_GPU_RESUME`, `resume`).
    pub er1: Er1Stats,
    /// ER2 hazard ranges (`VMMATE_GPU_HAZARD_RANGES`, docs/designs/gpu-hazard-ranges.md).
    pub er2: Er2Stats,
    /// The app's average CPU gap the keep-alive measured (microseconds) and the passes its
    /// auto gate held back (`VMMATE_GPU_KEEPALIVE=auto`).
    pub keepalive_gap_us: u64,
    pub keepalive_gated: u64,
    /// Pipeline-manifest prewarm (`prewarm`): seed entries accepted, background builds
    /// finished and their time (microseconds, worker threads), and first uses served by
    /// a prewarmed pipeline that was ready or still being built (waited for).
    pub prewarm_entries: u64,
    pub prewarm_built: u64,
    pub prewarm_build_us: u64,
    pub prewarm_ready: u64,
    pub prewarm_waited: u64,
    /// Prewarm jobs dropped because a shader translation they waited for (on the xlate pool) ran
    /// past the workers' wait (2 s); the draw then builds the pipeline itself.
    pub prewarm_translate_timeouts: u64,
    /// Prewarm worker threads, when the pool grew beyond its first two (0: it did not).
    pub prewarm_workers: u64,
    /// Builds the app asked for ahead (protocol 1.10 hints, D3D12 pipeline state objects),
    /// and hints dropped at the caps.
    pub prewarm_hints: u64,
    pub prewarm_hints_dropped: u64,
    /// Prewarm jobs a draw built itself before any worker took them.
    pub prewarm_taken_over: u64,
    /// First uses that did not find their pipeline ready (built on the draw path or waited
    /// for a prewarm build), and draws skipped instead of waiting (`VMMATE_SKIP_DRAW=1`).
    pub compile_waits: u64,
    pub skipped_draws: u64,
    /// Draw-side waits on a build that raised the workers' QoS (process-wide).
    pub prewarm_boosts: u64,
    /// Create-time compiles queued, base functions finished and their time in microseconds
    /// (`VMMATE_PREWARM_CREATE=1`).
    pub prewarm_create_jobs: u64,
    pub prewarm_create_built: u64,
    pub prewarm_create_us: u64,
    /// Metal 4 pipelines (`VMMATE_MTL4_PIPELINES` on, the default, pipeline.rs `Mtl4Pipes`): shader parts seen,
    /// unspecialised bases built (and their time, failures), specialisations (time, failures),
    /// classic builds of specialisable keys and bases queued from draws. Keys per part =
    /// (pipe_specialised + pipe_full_builds) / pipe_parts.
    pub pipe_parts: u64,
    pub pipe_unspec_builds: u64,
    pub pipe_unspec_us: u64,
    pub pipe_unspec_failures: u64,
    pub pipe_specialised: u64,
    pub pipe_specialise_us: u64,
    pub pipe_spec_failures: u64,
    pub pipe_full_builds: u64,
    pub pipe_bases_queued: u64,
    /// Start-up pipelines (docs/designs/startup-pipelines.md): of `pipeline_build_us`, the
    /// executor's time compiling or waiting for Metal libraries (microseconds); first draws that
    /// specialised a ready Metal 4 base; parts whose base was asked for from their first pairing;
    /// guesses queued, taken by a draw and wasted (built by a worker, used by no draw); worker
    /// failures a draw rebuilt itself (`VMMATE_STARTUP_PIPELINES=1`, for the executor's life).
    pub pipe_lib_wait_us: u64,
    pub pipe_base_ready: u64,
    pub pipe_first_bases: u64,
    pub guesses: u64,
    pub guess_taken: u64,
    pub guess_wasted: u64,
    pub pipe_fallbacks: u64,
    /// Compile lookahead (docs/designs/compile-lookahead.md; the `lookahead:` line's values):
    /// scans, ring records walked, distinct queued draw states resolved; compiles started ahead;
    /// first uses that found their lookahead pipeline finished, waited for it, or built it before
    /// a worker started; lookahead compiles no draw used so far, and of those the ones a first use
    /// found failed on their worker; candidates already built or with a job, naming an object the
    /// executor did not have, or not predicted (the last two once per ring position); scans that
    /// started over; creates run ahead of the executor and windows where that stopped
    /// (`VMMATE_CREATE_AHEAD=1`). All 0 with `VMMATE_COMPILE_LOOKAHEAD` off.
    pub lookahead_scans: u64,
    pub lookahead_records: u64,
    pub lookahead_draws: u64,
    pub lookahead_started: u64,
    pub lookahead_ready: u64,
    pub lookahead_waited: u64,
    pub lookahead_taken_over: u64,
    pub lookahead_wasted: u64,
    pub lookahead_failures: u64,
    pub lookahead_known: u64,
    pub lookahead_unresolved: u64,
    pub lookahead_unsupported: u64,
    pub lookahead_restarts: u64,
    pub lookahead_ahead_creates: u64,
    pub lookahead_ahead_create_stops: u64,
    /// First uses of a pipeline that had no job at all (built on the executor), the longest single
    /// first-use build on the executor and the longest single wait of a first use for a worker's
    /// build (microseconds); kept whatever the switches.
    pub pipe_exec_builds: u64,
    pub pipe_max_build_us: u64,
    pub pipe_max_wait_us: u64,
    /// Descriptor heap records written (protocol 1.19) and those written null because the
    /// object was unknown or of the wrong kind.
    pub heap_records: u64,
    pub heap_null_records: u64,
    /// Draws / dispatches that read heap ranges.
    pub heap_draws: u64,
    /// Compute threads whose loops the per-thread loop budget cut (`loophits`; each
    /// shader's first hit is logged; boundary column `LOOP_BUDGET_HITS`), read as command
    /// buffers retire.
    pub loop_budget_hits: u64,
    /// Texture records sent (`VMMATE_GPU_RECORDS`; one per stage whose textures changed)
    /// and textures declared for them (`useResources`, once per render encoder).
    pub records_sent: u64,
    pub record_declares: u64,
    /// Constant buffer bindings sent (setBuffer / setBytes per stage and slot).
    pub cb_binds: u64,
    /// CB-PAD: constant buffers sent as a padded copy (bound shorter than the shader reads;
    /// draws and dispatches) and the bytes of those copies, and buffers grown so that later
    /// binds need none (`VMMATE_GPU_CB_GROW`).
    pub cb_pad_binds: u64,
    pub cb_pad_bytes: u64,
    pub cb_grows: u64,
    /// Draws where a sampler slot that would take the A8 border remap (`VMMATE_A8_BORDER=1`,
    /// `a8border`) reads an A8 view and another texture in one shader: it kept the app's border.
    pub a8_border_conflicts: u64,
    /// IB-SUMMARY: indexed draws whose index bounds were checked and the indices read to do it
    /// (`VMMATE_IB_SUMMARY`: whole blocks are read once per index buffer contents version).
    pub ib_bounds_queries: u64,
    pub ib_indices_scanned: u64,
    /// Heap hazard sets declared on an encoder (`useResources`; once per encoder, heap
    /// version and read / write usage).
    pub heap_hazard_decls: u64,
    /// Lazy `Depth32Float` → `Depth32FloatStencil8` promotions (`VMMATE_GPU_LAZY_DEPTH=1`).
    pub lazy_depth_upgrades: u64,
}

/// One presented frame: tightly packed BGRA8 rows (`width * 4` bytes apart).
pub struct Frame<'a> {
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub sync_interval: u32,
    pub pixels: &'a [u8],
}

/// Fast hasher for `u32` ids (multiplicative; ids come from our own producer).
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    fn write_u64(&mut self, n: u64) {
        // Packed pairs (`bind::IndexSummary` ranges): fold the high half into the low bits.
        let x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = x ^ (x >> 32);
    }
    fn write_usize(&mut self, n: usize) {
        // Addresses (`passes::key`): the low bits are alignment, the high ones constant.
        self.0 = (n as u64 >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type IdMap<V> = HashMap<u32, V, BuildHasherDefault<IdHasher>>;

/// A render-target, depth-stencil or shader-resource view: `texture` is the Metal view
/// (or `parent` itself when the view covers all of it unchanged), `spec` what it was made
/// with, so it can be made again when `parent` is replaced (see
/// `Executor::upgrade_texture`).
struct View {
    kind: ViewKind,
    /// The viewed resource's id (the native-list side's backfill, `d12n::glue`).
    resource: u32,
    texture: Arc<Texture>,
    parent: Arc<Texture>,
    spec: Option<ViewSpec>,
    /// RTVs/DSVs: the depth planes (3D) or slices (arrays) of `texture` they render to.
    layers: Layers,
    /// A UNORM depth-stencil view: its largest value (2^24 - 1 for D24, stored as
    /// Depth32Float_Stencil8; 2^16 - 1 for D16), 0 for float depth. Its constant depth
    /// bias is applied in the vertex function (`Options::z_bias`) in those units.
    depth_unorm: u32,
    /// A typed buffer SRV on the address path (`texture` is then a zero texel).
    addr: Option<BufAddr>,
}

/// A typed buffer view's bytes for the address path (docs/designs/b3-dx12-ue5.md §11.2).
#[derive(Clone)]
struct BufAddr {
    buf: Arc<bind::Buf>,
    offset: u64,
    len: u64,
    /// The view's DXGI format (one of `vmmate_dxil::msl::TYPED_ADDRESS_FORMATS`).
    format: u32,
}

/// How a view was cut from its parent (None in [`View::spec`]: the parent itself).
#[derive(Clone)]
struct ViewSpec {
    format: PixelFormat,
    ty: vmmate_metal::TextureType,
    levels: std::ops::Range<u32>,
    slices: std::ops::Range<u32>,
    swizzle: vmmate_metal::Swizzles,
}

enum Object {
    Buffer(Arc<bind::Buf>),
    /// A texture and the DXGI format it was created with.
    Texture(Arc<Texture>, u32),
    View(View),
    /// An unordered access view (protocol 1.3, see `compute`).
    Uav(compute::Uav),
    /// A shader object (its translation may still run on a worker: `shader::Created`).
    Shader(shader::Created),
    /// A stream-output object (protocol 1.7), bound as the geometry stage.
    StreamOutput(Arc<shader::StreamOutput>),
    InputLayout(Arc<InputLayout>),
    Blend(Box<pipeline::BlendState>),
    Rasterizer(formats::Raster),
    DepthStencil(Arc<DepthStencilState>),
    /// A sampler state and its description (a descriptor heap builds an argument-buffer twin
    /// from it, `dheap`), and its opaque white twin for A8 views (`a8border`, when on).
    Sampler(
        Arc<Sampler>,
        vmmate_metal::SamplerDesc,
        Option<Arc<Sampler>>,
    ),
    /// A placement heap (protocol 1.12); None when Metal could not make it (resources
    /// placed in it get storage of their own).
    Heap(Option<Arc<bind::PlacedHeap>>),
    /// Tile memory of reserved textures (`tiled`); None when Metal could not make it.
    TilePool(Option<Arc<tiled::Pool>>),
}

/// The pass between BeginPass and EndPass. It survives interruptions (uploads, Present,
/// Fence, the end of a drain): the encoder is ended and reopened with Load actions.
struct Pass {
    targets: [Option<Arc<Texture>>; COLOR_SLOTS],
    layers: [Layers; COLOR_SLOTS],
    loads: [Load; COLOR_SLOTS],
    formats: [Option<PixelFormat>; COLOR_SLOTS],
    count: usize,
    /// Depth (+ stencil) attachment and its load actions.
    depth: Option<Arc<Texture>>,
    depth_layers: Layers,
    depth_load: Load<f64>,
    stencil_load: Load<u32>,
    width: u32,
    height: u32,
    /// Sample count of the attachments (all equal, checked at BeginPass).
    samples: u32,
    /// An encoder was opened for it before (the next opening resumes it).
    opened: bool,
    /// The depth attachment's UNORM maximum (see `View::depth_unorm`; 0: float).
    depth_unorm: u32,
    /// Skip-draw (`prewarm::SkipDraw`): every attachment is redrawn each frame (a back
    /// buffer, or cleared/discarded at the start of passes in this and an earlier frame).
    skip_ok: bool,
    /// The textures the attachments' views were cut from, for `tbdr`'s discards.
    parents: [Option<Arc<Texture>>; COLOR_SLOTS],
    depth_parent: Option<Arc<Texture>>,
    /// Metal failed to create an encoder for this pass (draws are skipped cleanly).
    failed: bool,
    /// Original colour-attachment signature before any post-failure MRT degradation.
    orig_sig: vmmate_metal::MrtPassSig,
    /// Bitmask of colour slots eligible for G-COVER `Load -> DontCare` on the first draw
    /// (`Load::Load`, single-layer, exact `(pass.width, pass.height)` match).
    cover_load_mask: u8,
    /// Bitmask of colour slots upgraded from `Load::Load` to `Load::DontCare` by G-COVER
    /// for the pending first `open_pass()` attempt (cleared on open; restored to `Load::Load`
    /// on P8 retry).
    cover_applied_mask: u8,
    /// Pending `(slots, bytes, is_static)` stats for an unconfirmed G-COVER `Load -> DontCare`
    /// upgrade; committed to `Tbdr` only when `open_pass()` succeeds (`Ok(())`).
    cover_pending: Option<(u32, u64, bool)>,
    /// True once the pass's first draw has been evaluated (or the pass opened eagerly/merged).
    first_draw_checked: bool,
}

impl Pass {
    /// SampleMask bits that address the pass's samples.
    fn sample_bits(&self) -> u32 {
        (1u32 << self.samples) - 1
    }

    /// No colour or depth attachment (UAV-only rendering).
    fn attachment_less(&self) -> bool {
        self.depth.is_none() && self.targets.iter().all(Option::is_none)
    }

    fn depth_format(&self) -> Option<PixelFormat> {
        self.depth.as_ref().map(|t| t.format())
    }

    /// Whether `next` has the same attachments (views and layers).
    fn same_attachments(&self, next: &Pass) -> bool {
        let same = |a: &Option<Arc<Texture>>, b: &Option<Arc<Texture>>| match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        self.count == next.count
            && (0..self.count).all(|i| {
                same(&self.targets[i], &next.targets[i]) && self.layers[i] == next.layers[i]
            })
            && same(&self.depth, &next.depth)
            && self.depth_layers == next.depth_layers
            && (self.count > 0 || self.depth.is_some())
    }

    /// No load action clears (the pass can continue an open encoder).
    fn loads_only(&self) -> bool {
        self.loads[..self.count]
            .iter()
            .all(|l| !matches!(l, Load::Clear(_)))
            && !matches!(self.depth_load, Load::Clear(_))
            && !matches!(self.stencil_load, Load::Clear(_))
    }

    /// Bitmask of single-layer colour slots with `Load::Load` whose attachment dimensions
    /// match `(self.width, self.height)` exactly (oversized RTVs are excluded so `DontCare`
    /// can never discard outer tiles).
    fn compute_cover_load_mask(&self) -> u8 {
        let mut mask = 0u8;
        for i in 0..self.count.min(COLOR_SLOTS) {
            if let Some(t) = &self.targets[i]
                && matches!(self.loads[i], Load::Load)
                && self.layers[i].count == 1
                && t.width() == self.width
                && t.height() == self.height
            {
                mask |= 1u8 << i;
            }
        }
        mask
    }
}

/// The upload heap a drain sees: read-only, or writable for `Readback`. The writable one is kept
/// as raw parts: the compile lookahead reads the heap through a copy of them
/// ([`Heap::parts`]) between the borrows `bytes` and `bytes_mut` hand out, never during one
/// from `bytes_mut`.
pub(crate) enum Heap<'a> {
    Ro(&'a [u8]),
    Rw(*mut u8, usize, std::marker::PhantomData<&'a mut [u8]>),
}

impl<'a> Heap<'a> {
    pub(crate) fn rw(b: &'a mut [u8]) -> Heap<'a> {
        Heap::Rw(b.as_mut_ptr(), b.len(), std::marker::PhantomData)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match *self {
            Heap::Ro(b) => b,
            // SAFETY: the parts of a `&'a mut [u8]` (`Heap::rw`), borrowed shared with `self`
            Heap::Rw(p, n, _) => unsafe { std::slice::from_raw_parts(p, n) },
        }
    }

    pub(crate) fn bytes_mut(&mut self) -> Option<HeapMut<'_>> {
        match *self {
            Heap::Ro(_) => None,
            Heap::Rw(p, n, _) => {
                #[cfg(debug_assertions)]
                HEAP_MUT.set(true);
                // SAFETY: as `bytes`, borrowed exclusively with `self`
                Some(HeapMut(unsafe { std::slice::from_raw_parts_mut(p, n) }))
            }
        }
    }

    /// The heap's address and length, for the compile lookahead's reads within this drain.
    pub(crate) fn parts(&self) -> (*const u8, usize) {
        match *self {
            Heap::Ro(b) => (b.as_ptr(), b.len()),
            Heap::Rw(p, n, _) => (p, n),
        }
    }
}

/// A `Heap::bytes_mut` borrow; debug builds note on this thread that it lives
/// ([`heap_mut_live`], asserted clear by the compile lookahead's heap read).
pub(crate) struct HeapMut<'h>(&'h mut [u8]);

impl std::ops::Deref for HeapMut<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0
    }
}

impl std::ops::DerefMut for HeapMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0
    }
}

impl Drop for HeapMut<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        HEAP_MUT.set(false);
    }
}

#[cfg(debug_assertions)]
thread_local! {
    static HEAP_MUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a `Heap::bytes_mut` borrow lives on this thread (debug builds).
#[cfg(debug_assertions)]
pub(crate) fn heap_mut_live() -> bool {
    HEAP_MUT.get()
}

/// Error hook: receives every error (decode, execution, ring) as it happens.
pub type ErrorHook = Box<dyn FnMut(&ExecError) + Send>;

/// Missed bounded GPU waits (no completion in between) that mark the GPU hung.
const HANG_MISSES: u8 = 2;

/// The hang state after a bounded wait timed out with `completed` the last completed serial:
/// (completed serial at the first miss, misses), and whether this miss latched the hang.
fn hang_miss(state: Option<(u64, u8)>, completed: u64) -> ((u64, u8), bool) {
    match state {
        Some((at, n)) if completed <= at => {
            let n2 = n.saturating_add(1).min(HANG_MISSES);
            ((at, n2), n < HANG_MISSES && n2 == HANG_MISSES)
        }
        // first miss, or the GPU completed work since the last one: suspected only
        _ => ((completed, 1), false),
    }
}

/// Why the executor waits for the whole queue ([`Executor::sync`]; the boundary columns of the
/// stall audit, docs/designs/stall-audit.md §2.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncCause {
    /// A draw or dispatch reads an index or short constant buffer the GPU wrote (audit E2).
    Draw,
    /// As `Draw`, the writer being a buffer copy run as a blit because the GPU was busy.
    DrawCopy,
    /// A buffer readback (Map(READ), indirect arguments, D3D12 staging reads).
    Readback,
    /// Stream-output bookkeeping, DrawAuto, SO statistics.
    StreamOut,
    /// Texture readbacks and depth/stencil copies through the CPU.
    Texture,
    /// Present's CPU copy of the back buffer (no zero-copy frame).
    Present,
    /// The descriptor-heap budget waits for destroyed heaps.
    Heap,
    /// The rest: wait_idle, frame dumps.
    Other,
    /// A GPU-route indirect draw's arguments read before its pipeline compiles (exec/indirect.rs
    /// `args_empty`): counted in `exec_sync` and the executor's `indirect_miss_syncs`, in no
    /// cause column, so `exec_sync_rb` keeps the readback route's syncs only.
    IndirectMiss,
}

impl SyncCause {
    /// The cause columns a sync is counted in.
    fn columns(self) -> &'static [usize] {
        use vmmate_bstats::col::*;
        match self {
            SyncCause::Draw => &[EXEC_SYNC_DRAW],
            SyncCause::DrawCopy => &[EXEC_SYNC_DRAW, EXEC_SYNC_DRAW_COPY],
            SyncCause::Readback => &[EXEC_SYNC_RB],
            SyncCause::StreamOut => &[EXEC_SYNC_SO],
            SyncCause::Texture => &[EXEC_SYNC_TEX],
            SyncCause::Present => &[EXEC_SYNC_PRESENT],
            SyncCause::Heap => &[EXEC_SYNC_HEAP],
            SyncCause::Other => &[EXEC_SYNC_OTHER],
            SyncCause::IndirectMiss => &[],
        }
    }
}

/// `VMMATE_PLACED_HEAPS`'s mode: `0` off (the kill switch), `2` mode 2, else 1 (on by default since
/// the all-on build, docs/release/all-on-switches.md).
fn placed_heaps_mode(v: Option<&str>) -> u8 {
    match v {
        Some("0") => 0,
        Some("2") => 2,
        _ => 1,
    }
}

/// `VMMATE_EXEC_SYNC_EVENT` (audit F2, docs/designs/stall-counters.md, on unless `0` since the
/// all-on build): a
/// whole-queue sync waits on the executor's shared event instead of polling.
fn sync_event_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| sync_event_switch(std::env::var("VMMATE_EXEC_SYNC_EVENT").ok().as_deref()))
}

fn sync_event_switch(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// `VMMATE_GPU_SYNC_TIMEOUT` (docs/designs/gpu-sync-timeout.md, on unless `0` since the all-on
/// build): the zero
/// texture's command-buffer wait (`Bindings::zero_gpu_texture`), the executor's one wait left
/// without a bound, gives up after [`fences::GPU_WAIT`] like the others.
pub(crate) fn sync_timeout_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| sync_event_switch(std::env::var("VMMATE_GPU_SYNC_TIMEOUT").ok().as_deref()))
}

/// G13 in-process trust mode `VMMATE_GPU_TRUST_INPROC` (default on, `0` off): with the producer
/// in this process, the ring consumer decodes records in place
/// ([`vmmate_gpucmd::Consumer::set_trusted`]) and the executor reads upload-heap payloads in
/// place instead of copying them out first ([`Executor::forbid_producer_memory`] turns the
/// executor's part off for a producer in another process).
pub fn trust_inproc() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_TRUST_INPROC").ok().as_deref())
    })
}

/// How late a wait woke (host seconds `woke`) after the GPU finished at `gpu_end` (host
/// seconds, 0: unknown), in ns; 0 when unknown or not after.
fn sync_late_ns(woke: f64, gpu_end: f64) -> u64 {
    if gpu_end <= 0.0 || woke <= gpu_end {
        return 0;
    }
    ((woke - gpu_end) * 1e9) as u64
}

/// Executes a command stream on one Metal device and queue.
pub struct Executor {
    device: Device,
    queue: Arc<Queue>,
    /// Window layer Presents copy on a queue of their own, after the frame's batch
    /// (present.rs `present_layer`): the app's fences cover its frame, not the copy.
    copies: present::LayerCopies,
    /// The depth target each frame's Present goes with (performance mode interp with
    /// `VMMATE_PERFMODE_DEPTH=auto`; None otherwise).
    fg_depth: Option<vmmate_upscale::profile::fg::DepthPick>,
    /// Reserved textures (`tiled`).
    tiles: tiled::Tiles,
    objects: IdMap<Object>,
    shaders: ShaderCache,
    pipelines: PipelineCache,
    bind: Bindings,
    /// Compute state (protocol 1.3): independent of passes.
    compute: compute::ComputeState,
    /// [`Executor::force_typed_address_path`].
    typed_address_all: bool,
    /// `VMMATE_A8_BORDER=1` (`a8border`): samplers created with an opaque black border get an
    /// opaque white twin for A8 views ([`Executor::force_a8_border_remap`]).
    a8_border: bool,
    /// `VMMATE_D3D12_CAPS=next` ([`Executor::set_caps_next`]): only then do ulong atomics
    /// (self-test, hello flag, RG32Uint ShaderAtomic usage, TYPELESS R32G32 as RG32Uint) apply,
    /// so the default mode keeps today's textures (review b3b MED-1).
    caps_next: bool,
    /// `VMMATE_D3D12_ASYNC_COMPUTE=1` (docs/designs/d3d12-async-compute.md, default off): the second
    /// queue D3D12 compute queues' work runs on (`lanes`).
    lanes: Option<Box<lanes::Lanes>>,
    /// G1 GPU-UNTRACKED (`VMMATE_GPU_UNTRACKED`, default on; off with async compute lanes): D3D
    /// buffers, textures and visibility buffers are created untracked and ordered by the queue's
    /// dependency engine (vmmate_metal::untracked).
    pub(crate) untracked: bool,
    /// `VMMATE_D3D12_RASTER=1` (docs/designs/d3d12-raster.md, default off): depth bounds
    /// and raster order offered in the hello, viewport arrays kept, ROVs ordered.
    raster: bool,
    /// Occlusion queries (`Ext::Occlusion`): None until the producer
    /// registers its cells.
    occl: Option<Box<occlusion::Occl>>,
    /// The executor's own kernels (UAV buffer clears, indirect-dispatch clamps), built on
    /// first use.
    kernels: Option<compute::Kernels>,
    /// Bound at raw/structured UAV slots nothing is bound to (size 0: every access is
    /// dropped / reads 0).
    dummy: vmmate_metal::Buffer,
    /// Stream-output statistics of every stream-output draw (`gs::SO_STATS_SLOT`): primitives
    /// needed, primitives written (GPU atomics, wrapping; `Ext::ReadStreamOutputStatistics`).
    so_stats: vmmate_metal::Buffer,
    /// D3D12 stream output (`so12.rs`): snapshots of the filled-size words, the query resolve.
    so12: so12::State,
    /// D3D11's default depth/stencil state (SetState depth_stencil 0).
    default_dss: Arc<DepthStencilState>,
    pass: Option<Pass>,
    /// Command buffer being encoded (`cb_used`: something was encoded into it).
    cb: Option<CommandBuffer>,
    cb_used: bool,
    /// Committed buffers not yet known finished, with the event value each signals when
    /// done (the queue completes in order).
    inflight: VecDeque<(CommandBuffer, u64)>,
    /// Completion: every commit signals `event` with the next `serial`.
    event: SharedEvent,
    /// Advances `event` in serial order from CPU completion handlers.
    serials: vmmate_metal::hold::SerialEvent,
    serial: u64,
    /// Highest serial known complete (event value, or a finished/failed buffer).
    completed: u64,
    /// Tessellation scratch ring (tess.rs) and the bytes it gave the command buffer being
    /// encoded: (its encoding serial, bytes).
    tess_ring: ring::Transient,
    tess_cb: (u64, u64),
    /// Indirect draws on the GPU (`exec/indirect.rs`).
    indirect: exec::indirect::State,
    /// Fences waiting for the GPU: (serial that completes them, fence value), in order.
    pending: VecDeque<(u64, u64)>,
    /// Asynchronous fence completion ([`Executor::enable_async_fences`]): fences are
    /// reported by a completion thread when the GPU finishes, not at the next drain.
    fences: Option<fences::Fences>,
    /// Imported IOSurfaces' uses (`Ext::ImportSurface`), per plane texture id (both
    /// planes share one): given back once the texture is destroyed and the GPU is done
    /// with the work that read it (`reaper`), so the surface's pool does not reuse it
    /// under that work.
    surface_uses: IdMap<Arc<vmmate_metal::SurfaceUse>>,
    /// Whole-texture CPU uploads per texture id, until `views::HOT_CPU_UPLOADS` flips it
    /// linear (`Executor::cpu_hot`). Only ids `create_texture` made without a GPU-written bind
    /// flag have an entry (opt-in); dropped at the flip and at Destroy.
    cpu_uploads: IdMap<u8>,
    /// `VMMATE_EXEC_UPLOAD_ZC` (`ring::zc_enabled`, cleared for good by a GPU hang).
    zc: bool,
    /// The upload heap as a no-copy MTLBuffer (its base and length, the buffer), made on
    /// first use; `None` with `zc_wrap_failed` when Metal refused or it is misaligned.
    heap_wrap: Option<(usize, usize, vmmate_metal::Buffer)>,
    zc_wrap_failed: bool,
    /// The heap of the drain being run is the producer's read-write mapping.
    heap_writable: bool,
    /// The last serial whose command buffers read the upload heap in place: detach and
    /// every fence wait for it (`Executor::shutdown_fences`, `Executor::fence`).
    heap_read_serial: u64,
    /// Highest encoding serial whose draws/dispatches bound a protocol 1.41 `Ext::CbSlab` buffer:
    /// fences wait on `self.early` (e.g. parallel job command buffers) before publishing completion.
    cb_slab_read_serial: u64,
    reaper: reap::Reaper,
    layout_serial: u64,
    /// The next Present's changed region (`PresentRegion`, protocol 1.2): left, top,
    /// right, bottom in texture pixels. Taken by that Present.
    present_region: Option<[u32; 4]>,
    /// GR1 (`Ext::GammaRamp`): the gamma ramp each window's Presents are shown through, at
    /// most [`vmmate_gpucmd::cmd::gamma::WINDOWS`] windows (the oldest dropped first).
    gamma: Vec<(u64, Box<[u16; vmmate_gpucmd::cmd::gamma::ENTRIES]>)>,
    /// HDR1 (`Ext::HdrOutput`): the windows whose Presents are not SDR and how they are encoded,
    /// at most [`vmmate_gpucmd::hdr::WINDOWS`] (the oldest dropped first).
    hdr: Vec<(u64, vmmate_gpucmd::hdr::Output)>,
    /// Presents the sink deferred (`Target::Defer`), at most one per window: shown by
    /// `present_deferred` once due.
    deferred: Vec<present::Deferred>,
    /// Commands run other than Present and Fence: any of them may write the texture a deferred
    /// Present keeps (swap chains reuse their back buffers), so a deferral made at another count
    /// is dropped instead of shown (`present_deferred`).
    writes: u64,
    /// MetalFX upscalers per front-end context (protocol 1.22, upscale.rs).
    upscale: upscale::Upscalers,
    readback: Vec<u8>,
    /// Zero-copy Presents: the presenter thread (started on first use) and no-copy
    /// buffers over the sink's memory.
    presenter: Option<present::Presenter>,
    /// ... their gated copies on a queue of their own (FQ1, `present::FrameCopies`).
    frame_copies: present::FrameCopies,
    /// Zero-copy window layer presents (`VMMATE_PRESENT_ZEROCOPY`, default on; 0 copies).
    layer_zc: present::ZeroCopy,
    /// Zero-copy layer presents in the frame's own buffer (`VMMATE_PRESENT_INCB`, default on).
    layer_incb: present::InCbPresents,
    targets: present::TargetBuffers,
    stats: Stats,
    /// Compute shaders' loop-budget hit words.
    loop_hits: loophits::LoopHits,
    /// Set by a bounded GPU wait that timed out: (`completed` then, missed waits since).
    /// One miss may be a legitimate long job: the next wait blocks [`fences::GPU_WAIT`]
    /// again. A second miss with no completion in between latches the hang: waits then poll
    /// once instead of blocking (a hung GPU costs two timeouts, not one per later
    /// tessellated draw or sync) and the consumer's status reports it to the producer
    /// (`Consumer::set_gpu_hung`: the D3D12 front end removes the device). Cleared when the
    /// GPU completes past it.
    gpu_hung: Option<(u64, u8)>,
    /// `cbbudget`: Metal has failed every command buffer for a long while (it ignores this
    /// process's submissions, or revoked its access), or, with `VMMATE_GPU_REMOVE_LATCH` on,
    /// the watchdog killed one. Reported like a hang; never cleared.
    gpu_lost: bool,
    stopped: Option<RingError>,
    hook: Option<ErrorHook>,
    /// The completeness counters a stats writer reads ([`Executor::live_counts`]).
    live: Arc<LiveCounts>,
    /// Runtime-derived TBDR tile-memory limits for `self.device`.
    tile_limits: vmmate_metal::TileLimits,
    /// Failure deduplication + post-failure MRT trimming (`VMMATE_GPU_MRT_DEGRADE=1`, default off).
    mrt_degrade: vmmate_metal::MrtDegradeState,
    logged: u32,
    last_error: Option<ExecError>,
    /// Debug frame dump ([`Executor::set_dump`]).
    dump: Option<dump::Dump>,
    /// Producer memory regions wrapped as buffers (`BufferMemory`): address -> (buffer
    /// id, buffer over it).
    memory: std::collections::HashMap<u64, (u32, Arc<bind::Buf>)>,
    /// Recycled buffers for renames and staging (`pool`).
    pool: pool::BufferPool,
    /// Render-pass churn reductions (`passes`) and what the batch references.
    passopt: passes::PassOpts,
    /// Tessellation pre-pass hoisting state (`tess::Hoist`, design 12.26).
    tess_hoist: tess::Hoist,
    batch: passes::Batch,
    /// The open batch encoded a geometry-shader, stream-output or D3D12 mesh draw: its
    /// commit claims the host-wide token first (`soserial`, `VMMATE_GPU_SO_SERIAL=1`).
    so_marked: bool,
    /// That token's claim side: made at the first marked commit with the switch on.
    so_serial: Option<Box<soserial::SoSerial>>,
    /// Command buffers of the batch other than its last (prologues) not yet known finished,
    /// with the batch's serial: the batch completes once all of them have (`retire`).
    early: VecDeque<(vmmate_metal::Completion, u64)>,
    /// Anything encoded in the batch (any command buffer) since the last commit.
    batch_used: bool,
    /// The last pass's encoder was left open at its EndPass (`passes`: the next pass may
    /// continue it). Cleared whenever an encoder ends or another one opens.
    linger: bool,
    /// Render encoders opened in the open command buffer (`MAX_ENCODERS_PER_BUFFER`).
    cb_encoders: u32,
    /// How much work one command buffer may hold (`VMMATE_GPU_PROGRESS`, default on, `cbbudget`).
    cb_budget: cbbudget::CbBudget,
    /// The next commit is a split made because of `cb_budget`.
    cb_split: bool,
    /// The pass before the current one (its attachments, for merging).
    prev_pass: Option<Pass>,
    /// Out-of-pass clears held back for the next pass (`passes`).
    held_clears: Vec<passes::HeldClear>,
    /// ER1 gpu-resume: UAV splits and merge identity (`resume`).
    er1: resume::Er1,
    /// ER2 hazard ranges (`hazard`, `VMMATE_GPU_HAZARD_RANGES`).
    er2: hazard::Mode,
    /// Tile traffic: deferred store actions, discards, counters (`tbdr`).
    tbdr: tbdr::Tbdr,
    /// `VMMATE_GPU_PASSCHECK=1` (`check`): looked up at the first drain.
    check: Option<check::Check>,
    check_init: bool,
    /// The producer runs in another process ([`Executor::forbid_producer_memory`]):
    /// addresses in its commands mean nothing here.
    foreign_producer: bool,
    /// GPU clock keep-alive (`warm`), started at the first visible Present when
    /// `VMMATE_GPU_KEEPALIVE` asks for it; `warm_tried`: that start was attempted.
    warm: Option<warm::Warmer>,
    warm_tried: bool,
    /// Pipeline manifest (`prewarm`, `VMMATE_PIPELINES`): this process's record, the
    /// seed's background builds, and input layouts interned by their elements.
    record: Option<prewarm::Recorder>,
    prewarm: Option<prewarm::Prewarm>,
    /// This process is the controller's shader replay run (`replay`, `VMMATE_SHADER_REPLAY_RUN=1`).
    replay_run: bool,
    /// The start-up phase and its `startup:` line (docs/designs/startup-compile.md).
    startup: startup::Startup,
    /// Start-up pipelines (`VMMATE_STARTUP_PIPELINES=1`, docs/designs/startup-pipelines.md): on;
    /// the create-time pairing (None once the start-up phase ended or a D3D12 hint arrived); the
    /// output state guesses take (the latest draw's); triples waiting for a first one.
    pipes: bool,
    pairing: Option<Box<vmmate_gpucmd::startpipe::Pairing>>,
    guess_out: Option<pipeline::GuessOut>,
    guess_wait: Vec<vmmate_gpucmd::startpipe::Triple>,
    /// The compile lookahead (`VMMATE_COMPILE_LOOKAHEAD=1`, docs/designs/compile-lookahead.md) and
    /// the `lookahead:` line's state.
    lookahead: lookahead::Lookahead,
    /// Skip-draw-instead-of-wait (`VMMATE_SKIP_DRAW=1`, zero-stutter.md) and its readback
    /// marks.
    skip: prewarm::SkipDraw,
    layout_ids: HashMap<Vec<vmmate_gpucmd::manifest::Element>, u64>,
    /// Protocol 1.11 `ViewSwizzle`: the swizzle the next `CreateView` of that id takes.
    view_swizzle: Option<(u32, [u8; 4])>,
    /// Protocol 1.12 `Place`: (resource, heap, offset, reserved size) for the next create.
    placement: Option<(u32, u32, u64, u64)>,
    /// Which `CreateHeap` heaps get Metal memory: 0 none (`VMMATE_PLACED_HEAPS`, the
    /// default), 1 texture heaps, 2 buffer and texture heaps (`exec::create_heap`).
    placed_heaps: u8,
    /// Live placement heaps of this stream against their caps (`exec::create_heap`).
    heap_budget: Arc<bind::HeapBudget>,
    /// Protocol 1.19 descriptor heaps (bindless).
    heaps: dheap::Heaps,
    /// Presents of non-8-bit back buffers (RGB10A2, RGBA16F: HDR swap chains): the pipelines
    /// that convert them into 8-bit BGRA images, and those images (`present::convert`).
    present_conv: present::Convert,
    /// Native D3D12 lists on Metal 4 (`d12n::glue`): made from `n12_probe` at the
    /// first 1.39 record; None before that and when the path is off.
    n12: Option<Box<d12n::glue::Side12>>,
    /// The MTL4 queue probed at start (`d12n::glue::Probe12`): the hello offers native lists, and
    /// `n12` is made from it at the first 1.39 record (classic apps never pay for Reg12).
    n12_probe: Option<d12n::glue::Probe12>,
    /// `n12` is taken out for a Native12 call (`d12n::glue`), with its safe completed value
    /// at that point: no n12 hook may run then, and `release_serial` stays clamped by it.
    n12_open: Option<u64>,
    /// The side could not be made although the hello offered native lists: 1.39 records are
    /// answered with refusals (the producer replays).
    n12_failed: bool,
    /// Lists an Execute12 named while `n12_failed` (lost; the device word turns the producer
    /// to the replay at its next close).
    n12_failed_lost: u64,
    /// Protocol 1.40 (`Ext::PersistPass`): graphics bindings survive `BeginPass` and unbound
    /// `Clear*`/`Discard` inside an open pass do not end the pass.
    persist_pass: bool,
    /// PQ1 (`VMMATE_D3D12_MTL4_PRESENT=1`): test override (`Executor::set_d3d12_mtl4_present`).
    n12_present: Option<bool>,
    /// Tests (PQ1 GPU probe): capture a retained handle to the last in-CB/MTL4 presented
    /// drawable's texture for direct readback (`framebufferOnly = NO`).
    #[cfg(test)]
    test_capture_drawable: bool,
    #[cfg(test)]
    test_last_drawable: Option<vmmate_metal::Texture>,
}

/// `VMMATE_GPU_RECORDS=1`: vertex and pixel shaders read their SRV textures through
/// texture records (metal4-encoding.md section 10; default off). Needs argument buffers
/// tier 2 (every Apple7+ GPU, asked at run time); otherwise the slot path is kept and
/// that is said once.
fn texture_records_from_env(device: &Device) -> bool {
    if !crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_RECORDS").ok().as_deref()) {
        return false;
    }
    let tier = device.gpu_caps().argument_buffers_tier;
    if tier < 2 {
        eprintln!("vmmate-gpu: VMMATE_GPU_RECORDS=1 ignored: argument buffers tier {tier}");
        return false;
    }
    true
}

/// Shortest wait for the executor's event once the work itself was seen to end: the event is set
/// from the CPU right after it.
const SYNC_SLACK: std::time::Duration = std::time::Duration::from_millis(100);

/// Longest a drain with nothing to execute blocks for the oldest pending fence.
pub const FENCE_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Default logging (no hook): the first few errors go to stderr, the rest are counted.
const LOG_LIMIT: u32 = 32;

impl Executor {
    pub fn new(device: Device) -> Result<Executor, String> {
        let queue = device.new_queue()?;
        // D3D11 default sampler: MIN_MAG_MIP_LINEAR, CLAMP, LOD -FLT_MAX..FLT_MAX,
        // border (1, 1, 1, 1).
        let default = vmmate_gpucmd::cmd::SamplerDesc {
            filter: 0x15,
            address: [3; 3],
            max_anisotropy: 1,
            comparison: 1,
            border: [1.0; 4],
            min_lod: -f32::MAX,
            max_lod: f32::MAX,
            ..Default::default()
        };
        let default = formats::sampler(&default).map_err(|e| format!("{e:?}"))?;
        let default_sampler = Arc::new(device.new_sampler(&default)?);
        let dss = |d| device.new_depth_stencil_state(&d).map(Arc::new);
        let default_dss = dss(formats::depth_stencil(&formats::default_depth_stencil())?)?;
        let no_depth = dss(DepthStencilDesc::DISABLED)?;
        let event = device.new_shared_event()?;
        let serials = vmmate_metal::hold::SerialEvent::new(&event);
        let mut bind = Bindings::new(default_sampler, no_depth);
        bind.dynamic_strides = device.supports_dynamic_strides();
        bind.restride_arena =
            bind::restride_arena_switch(vmmate_brand::var("VMMATE_RESTRIDE_ARENA").ok().as_deref());
        bind.robust_vertex =
            bind::robust_vertex_switch(vmmate_brand::var("VMMATE_ROBUST_VERTEX").ok().as_deref());
        let dummy = device.new_buffer(bind::DUMMY_BYTES)?;
        let so_stats = device.new_buffer_with_bytes(&[0u8; 16])?;
        let mtl4 = pipeline::Mtl4Pipes::for_device(&device);
        let pipes = prewarm::pipelines_enabled();
        if let Some(m) = &mtl4 {
            m.set_first_base(pipes);
        }
        let mut pipelines = PipelineCache::with_mtl4(mtl4.clone());
        pipelines.rebuild_failed = pipes;
        // before prewarm and before any CreateShader: every translation reads msl_opt(), whose
        // MslOpt::HWLD follows this self-test
        if shader::msl_switches().has(vmmate_dxbc::msl::MslOpt::HWLD) {
            selftest::hwld(&device);
        }
        let (record, prewarm) = prewarm::from_env(&device, mtl4);
        let lookahead = lookahead::Lookahead::new(
            prewarm::lookahead_enabled(),
            bind.dynamic_strides,
            std::time::Instant::now(),
        );
        let heap_bytes_cap = device.recommended_max_working_set_size() / HEAP_WORKING_SET_SHARE;
        let texture_records = texture_records_from_env(&device);
        passtime::init(&device);
        let raster = vmmate_brand::var("VMMATE_D3D12_RASTER").as_deref() == Ok("1");
        let lanes = lanes::Lanes::from_env(&device);
        let untracked =
            vmmate_metal::untracked::enabled() && lanes.is_none() && queue.enable_untracked();
        let tile_limits = device.tile_limits();
        let mrt_degrade =
            vmmate_metal::MrtDegradeState::new(vmmate_metal::MrtDegradeState::parse_env(
                vmmate_brand::var("VMMATE_GPU_MRT_DEGRADE").ok().as_deref(),
            ));
        bind.view_arrays = raster;
        if raster {
            vmmate_dxil::msl::set_raster_order(true);
        }
        let mut executor = Executor {
            lanes,
            untracked,
            raster,
            event,
            serials,
            indirect: Default::default(),
            serial: 0,
            completed: 0,
            tess_ring: ring::Transient::with_chunk(tess::RING_CHUNK, tess::RING_FREE),
            tess_cb: (0, 0),
            pending: VecDeque::new(),
            fences: None,
            surface_uses: IdMap::default(),
            cpu_uploads: IdMap::default(),
            zc: ring::zc_enabled(),
            heap_wrap: None,
            zc_wrap_failed: false,
            heap_writable: false,
            heap_read_serial: 0,
            cb_slab_read_serial: 0,
            reaper: reap::Reaper::default(),
            bind,
            compute: compute::ComputeState::new(),
            kernels: None,
            dummy,
            so_stats,
            so12: so12::State::default(),
            default_dss,
            device,
            queue: Arc::new(queue),
            copies: present::LayerCopies::default(),
            fg_depth: (vmmate_upscale::profile::Perf::current().mode.generates()
                && vmmate_upscale::profile::fg::Fg::current().depth_auto)
                .then(vmmate_upscale::profile::fg::DepthPick::new),
            tiles: tiled::Tiles::default(),
            objects: IdMap::default(),
            shaders: ShaderCache::with_texture_records(texture_records),
            pipelines,
            pass: None,
            cb: None,
            cb_used: false,
            inflight: VecDeque::new(),
            layout_serial: 0,
            present_region: None,
            gamma: Vec::new(),
            hdr: Vec::new(),
            deferred: Vec::new(),
            writes: 0,
            upscale: upscale::Upscalers::default(),
            readback: Vec::new(),
            presenter: None,
            frame_copies: present::FrameCopies::default(),
            layer_zc: present::ZeroCopy::default(),
            layer_incb: present::InCbPresents::default(),
            targets: present::TargetBuffers::default(),
            stats: Stats::default(),
            loop_hits: loophits::LoopHits::default(),
            gpu_hung: None,
            gpu_lost: false,
            stopped: None,
            startup: startup::Startup::new(std::time::Instant::now()),
            pipes,
            pairing: pipes.then(|| {
                Box::new(vmmate_gpucmd::startpipe::Pairing::new(
                    vmmate_gpucmd::startpipe::MAX_GUESSES,
                ))
            }),
            guess_out: None,
            guess_wait: Vec::new(),
            hook: None,
            live: Arc::default(),
            tile_limits,
            mrt_degrade,
            logged: 0,
            last_error: None,
            dump: None,
            memory: std::collections::HashMap::new(),
            pool: {
                let mut p = pool::BufferPool::default();
                p.ordered = untracked;
                p
            },
            passopt: passes::PassOpts::from_env(),
            tess_hoist: tess::Hoist::default(),
            batch: passes::Batch::default(),
            so_marked: false,
            so_serial: None,
            early: VecDeque::new(),
            batch_used: false,
            linger: false,
            cb_encoders: 0,
            cb_budget: cbbudget::CbBudget::default(),
            cb_split: false,
            prev_pass: None,
            held_clears: Vec::new(),
            er1: resume::Er1::from_env(),
            er2: hazard::Mode::from_env(),
            tbdr: tbdr::Tbdr::new(tbdr::Mode::from_env()),
            check: None,
            check_init: false,
            foreign_producer: false,
            warm: None,
            warm_tried: false,
            record,
            replay_run: replay::run_enabled(),
            prewarm,
            lookahead,
            skip: prewarm::SkipDraw::from_env(),
            view_swizzle: None,
            placement: None,
            placed_heaps: placed_heaps_mode(
                vmmate_brand::var("VMMATE_PLACED_HEAPS").ok().as_deref(),
            ),
            layout_ids: HashMap::new(),
            heap_budget: Arc::new(bind::HeapBudget::new(MAX_HEAPS, heap_bytes_cap)),
            heaps: dheap::Heaps::default(),
            present_conv: present::Convert::default(),
            typed_address_all: false,
            a8_border: a8border::enabled(),
            caps_next: selftest::caps_next_env(
                vmmate_brand::var("VMMATE_D3D12_CAPS").ok().as_deref(),
            ),
            occl: None,
            n12: None,
            n12_probe: None,
            n12_open: None,
            n12_failed: false,
            n12_failed_lost: 0,
            persist_pass: false,
            n12_present: None,
            #[cfg(test)]
            test_capture_drawable: false,
            #[cfg(test)]
            test_last_drawable: None,
        };
        // (at start, so the GPU hello says whether ExecuteIndirect root arguments can run here)
        executor.build_root_fill(exec::roots::FILL);
        // (before the hello is published: it says whether native D3D12 lists run here)
        executor.n12_probe = d12n::glue::Probe12::new(&executor);
        shader::DXBC_NEXT_ROUTE.attach();
        Ok(executor)
    }

    /// The producer is another process (the GPU process): commands that name producer
    /// memory by address (1.4 `BufferMemory`, 1.5 `ReadbackMemory`) are refused instead
    /// of wrapping whatever this process has at that address. The consumer also
    /// advertises 1.3 ([`vmmate_gpucmd::Consumer::advertise_minor`]) so a well-behaved
    /// producer never sends them. Upload-heap payloads are copied out again before use
    /// (no in-process trust, [`trust_inproc`]).
    pub fn forbid_producer_memory(&mut self) {
        self.foreign_producer = true;
        // native lists read the producer's arenas by address (nothing was sent yet)
        self.n12 = None;
        self.n12_probe = None;
    }

    /// The system default Metal device.
    pub fn system_default() -> Result<Executor, String> {
        Executor::new(Device::system_default().ok_or("no Metal device")?)
    }

    /// Reports fences complete as soon as the GPU finishes their work (a completion thread
    /// writes the ring's completed-fence word), instead of only during drains; returns
    /// the handle threads can block on for a fence. Idempotent.
    ///
    /// # Safety
    /// `consumer`'s ring mapping must stay valid until [`Executor::shutdown_fences`]
    /// returns or the executor is dropped.
    pub unsafe fn enable_async_fences(&mut self, consumer: &Consumer) -> Arc<Completed> {
        let f = self.fences.get_or_insert_with(|| {
            // SAFETY: forwarded caller contract (the cell dies with `Fences`, which
            // `shutdown_fences` / drop end).
            fences::Fences::new(Some(unsafe { consumer.fence_cell() }))
        });
        if let Some(s) = &self.so_serial {
            f.set_so_release(s.releaser().clone());
        }
        f.completed.clone()
    }

    /// Waits for every fence the completion thread watches, then stops it: nothing
    /// writes the ring afterwards, and [`Completed`] waiters return at once.
    pub fn shutdown_fences(&mut self) {
        // Zero-copy uploads and dynamic CB slabs: the producer frees the upload heap and
        // slab mappings once detach returns, so the GPU's last reads of them must be over
        // (bounded: a hung GPU is counted, not waited for).
        let read_serial = self.heap_read_serial.max(self.cb_slab_read_serial);
        if read_serial > self.completed && self.wait_serial(0, read_serial).is_err() {
            self.stats.zc_detach_timeouts += 1;
            eprintln!("vmmate-gpu: detach: GPU reads of shared memory did not finish in time");
        }
        self.heap_wrap = None;
        if let Some(f) = self.fences.as_mut() {
            f.shutdown();
        }
    }

    /// The frame copy queue (FQ1) on or off from the next Present, whatever
    /// `VMMATE_FRAME_COPY_QUEUE` says. For tests.
    pub fn set_frame_copy_queue(&mut self, on: bool) {
        self.frame_copies.forced = Some(on);
    }

    /// Zero-copy window layer presents at `mode` (0 copies, 1 flip swap chains, 2 also blt
    /// DISCARD) from the next Present, whatever `VMMATE_PRESENT_ZEROCOPY` says. For tests.
    pub fn set_present_zero_copy(&mut self, mode: u8) {
        self.layer_zc.forced = Some(mode);
    }

    /// Zero-copy layer presents in the frame's own command buffer on or off from the next
    /// Present, whatever `VMMATE_PRESENT_INCB` says. For tests.
    pub fn set_present_incb(&mut self, on: bool) {
        self.layer_incb.forced = Some(on);
    }

    /// PQ1: native D3D12 in-CB layer presents on the Metal 4 queue on or off from the next
    /// Present/Execute12, whatever `VMMATE_D3D12_MTL4_PRESENT` says. For tests.
    pub fn set_d3d12_mtl4_present(&mut self, on: bool) {
        self.n12_present = Some(on);
        if let Some(side) = self.n12.as_mut() {
            side.native.present = on;
        }
    }

    /// Tests (PQ1 probe): when `on`, the next in-CB / MTL4 layer present stores a handle to the
    /// drawable's texture ([`Self::take_test_last_drawable`]) for readback.
    #[cfg(test)]
    pub(crate) fn set_test_capture_drawable(&mut self, on: bool) {
        self.test_capture_drawable = on;
        if !on {
            self.test_last_drawable = None;
        }
    }

    /// Tests (PQ1 probe): takes the drawable texture captured by the last in-CB / MTL4 present.
    #[cfg(test)]
    pub(crate) fn take_test_last_drawable(&mut self) -> Option<vmmate_metal::Texture> {
        self.test_last_drawable.take()
    }

    /// The in-CB draw's RCAS weight (None: performance mode's, as the feed thread draws).
    /// For tests.
    pub fn set_present_incb_sharpness(&mut self, sharp: Option<f32>) {
        self.layer_incb.sharp = sharp;
    }

    /// The frame route's Present queue depth policy (LQ1, `VMMATE_FRAME_LATENCY` by default),
    /// from the next Present on. For tests.
    pub fn set_frame_latency(&mut self, mode: vmmate_gpucmd::latency::Mode) -> Result<(), String> {
        if self.presenter.is_none() {
            self.presenter = Some(present::Presenter::new(&self.device)?);
        }
        if let Some(p) = self.presenter.as_mut() {
            p.set_latency_mode(mode);
        }
        Ok(())
    }

    /// Texture records (`VMMATE_GPU_RECORDS`, metal4-encoding.md section 10) for shaders
    /// translated from now on (each shader keeps the layout it was translated with).
    /// Ignored without argument buffers tier 2. For A/B runs and tests.
    pub fn set_texture_records(&mut self, on: bool) {
        self.shaders.texture_records = on && self.device.gpu_caps().argument_buffers_tier >= 2;
    }

    /// Whether shaders translated from now on use texture records.
    pub fn texture_records(&self) -> bool {
        self.shaders.texture_records
    }

    pub fn set_pass_churn(&mut self, hoist: bool, merge: bool, fold: bool) {
        self.passopt = passes::PassOpts {
            hoist,
            merge,
            fold,
            resume: false,
        };
    }

    /// ER1 gpu-resume (`resume`; default from `VMMATE_GPU_RESUME`, off after
    /// [`Executor::set_pass_churn`]). For A/B runs and tests; set it before the first command:
    /// the tracker resolves only the views whose creates it saw (others read as opaque).
    pub fn set_resume(&mut self, mode: vmmate_gpucmd::resume::Mode) {
        self.er1.mode = mode;
        self.passopt.resume = true;
    }

    /// ER2 hazard ranges (default from `VMMATE_GPU_HAZARD_RANGES`: `1` on, `2` only the
    /// hazard fixes, else off). For A/B runs and tests.
    pub fn set_hazard_ranges(&mut self, value: &str) {
        self.er2 = hazard::Mode::parse(Some(value));
    }

    /// Tile-traffic reductions (`tbdr`: deferred DontCare stores, discarded loads); default
    /// from `VMMATE_GPU_PASSOPT`. For A/B runs and tests; takes effect at the next pass.
    pub fn set_passopt(&mut self, on: bool) {
        if self.has_deferred_pass_clears() {
            self.open_pass();
        }
        self.tbdr.mode = if on { tbdr::Mode::On } else { tbdr::Mode::Off };
        self.tbdr.held_discards.clear();
        if self.tbdr.clear_elide.enabled() {
            self.tbdr.clear_elide.bump_epoch();
        }
        if !on {
            self.set_tbdr_spec(vmmate_gpucmd::tbdrspec::Mode::Off);
        }
    }

    /// Persistent pass bindings (`MINOR_PERSIST_PASS`) for tests; normal streams
    /// negotiate it in-band with `Ext::PersistPass`.
    pub fn set_persist_pass(&mut self, on: bool) {
        self.persist_pass = on;
    }

    /// `Ext::PersistPass`: switch pass-boundary binding persistence outside a pass and reset
    /// graphics bindings so producer shadows and consumer state start from a clean slate.
    pub(crate) fn apply_persist_pass(&mut self, op: u16, persist: bool) -> Result<(), ExecError> {
        if self.pass.is_some() {
            return Err(ExecError::BadValue {
                op,
                what: "PersistPass inside an open pass",
            });
        }
        self.end_encoder();
        self.persist_pass = persist;
        self.bind.reset();
        self.tbdr.ps_uavs.clear();
        if self.lookahead.on {
            self.lookahead.live = Default::default();
        }
        Ok(())
    }

    /// Exact redundant-clear elision (`VMMATE_GPU_CLEAR_ELIDE=1`, default off).
    /// Call before creating non-DEFAULT textures in tests; existing imported/shared textures
    /// are pinned here defensively.
    pub fn set_clear_elide(&mut self, on: bool) {
        self.tbdr.clear_elide.set_enabled(on);
        if on {
            let mut pin: Vec<Arc<Texture>> = Vec::new();
            for (&id, obj) in &self.objects {
                if let Object::Texture(t, _) = obj
                    && (self.surface_uses.contains_key(&id) || crate::shared::SHARED.holds(t))
                {
                    pin.push(t.clone());
                }
            }
            for t in pin {
                self.tbdr.clear_elide_pin(&t);
            }
        }
    }

    /// Speculative stores and memoryless transients (`tbdr`); default from
    /// `VMMATE_TBDR_SPEC`, needs the tile reductions on. For A/B runs and tests: starts
    /// learning afresh.
    pub fn set_tbdr_spec(&mut self, mode: vmmate_gpucmd::tbdrspec::Mode) {
        self.tbdr.reset_spec(mode);
    }

    /// Two-phase encoder attach and aspect-aware TB2 loads/reads (`VMMATE_TBDR_ASPECT`,
    /// default off). For A/B runs and tests.
    pub fn set_tbdr_aspect(&mut self, on: bool) {
        self.tbdr.set_spec_aspect(on);
    }

    /// Post-failure MRT trimming (`VMMATE_GPU_MRT_DEGRADE=1`, default off).
    /// Acts only after a real Metal render-pass failure. For A/B runs and tests.
    pub fn set_mrt_degrade(&mut self, on: bool) {
        self.mrt_degrade.set_degrade(on);
    }

    /// Coverage-proven `Load -> DontCare` for full-screen first draws (`VMMATE_TBDR_COVER`,
    /// default off). For A/B runs and tests.
    pub fn set_tbdr_cover(&mut self, mode: CoverMode) {
        // Realize any deferred Load::Clear before switching modes mid-pass (RP2 M4).
        if self.has_deferred_pass_clears() {
            self.open_pass();
        }
        if !mode.is_observing()
            && let Some(p) = self.pass.as_mut()
        {
            p.cover_load_mask = 0;
            p.first_draw_checked = true;
        }
        self.tbdr.set_cover_mode(mode);
    }

    /// Test-only fault injection: causes the next `Bindings::prepare()` call to return an
    /// error after `open_pass()` so tests can verify G-COVER's post-open rollback preserves
    /// prior attachment contents identically to `CoverMode::Off` (880 M1).
    #[doc(hidden)]
    pub fn force_next_prepare_fail_for_test(&mut self) {
        self.bind.force_prepare_fail_once = true;
    }

    /// Test-only accessor returning `(storage, usage)` for texture object `id` so GPU tests
    /// can assert `StorageMode::Private` and absence of `TextureUsage::PIXEL_FORMAT_VIEW`
    /// (lossless compression preserved; 880 row 915 L1).
    #[doc(hidden)]
    pub fn texture_storage_usage_for_test(
        &self,
        id: u32,
    ) -> Option<(vmmate_metal::StorageMode, vmmate_metal::TextureUsage)> {
        match self.objects.get(&id) {
            Some(Object::Texture(t, _)) => Some((t.storage(), t.usage())),
            _ => None,
        }
    }

    /// Cumulative G-COVER counters (`VMMATE_TBDR_COVER=log|1`).
    pub fn tbdr_cover_stats(&self) -> CoverStats {
        self.tbdr.cover_stats()
    }

    #[inline]
    pub(crate) fn has_deferred_pass_clears(&self) -> bool {
        self.pass
            .as_ref()
            .is_some_and(|p| !p.opened && !p.failed && !p.loads_only())
    }

    #[inline]
    pub(crate) fn flush_deferred_pass_clears_core(&mut self, cmd: &vmmate_gpucmd::Cmd<'_>) {
        if self.has_deferred_pass_clears()
            && !cover::core_may_defer_pass(cmd, |id| {
                matches!(self.objects.get(&id), Some(Object::Buffer(_)))
            })
        {
            self.open_pass();
        }
    }

    #[inline]
    pub(crate) fn flush_deferred_pass_clears_ext(&mut self, cmd: &Ext<'_>) {
        if self.has_deferred_pass_clears() && !cover::ext_may_defer_pass(cmd) {
            self.open_pass();
        }
    }

    /// Fail-safe rollback when `open_pass_cover()` opened an encoder with G-COVER
    /// `Load::DontCare` on `cover_mask` slots, and the first draw aborted before reaching
    /// `e.draw` / `e.draw_indexed` (e.g. `prepare()` error or empty scissor; 880 M1):
    /// sets `Store::DontCare` (and disables resolve) on those slots so their old contents
    /// remain untouched while any `Load::Clear` on other slots still stores, rolls back TBDR
    /// tracking, and ends the encoder so subsequent draws reopen with `Load::Load`.
    pub(crate) fn rollback_unissued_cover_open(&mut self, cover_mask: u8) {
        if cover_mask == 0 {
            return;
        }
        if let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) {
            for i in 0..COLOR_SLOTS {
                if (cover_mask & (1u8 << i)) != 0 {
                    e.set_resolve(i, false);
                    e.set_store(
                        vmmate_metal::Attachment::Color(i),
                        vmmate_metal::Store::DontCare,
                    );
                }
            }
        }
        self.tbdr.rollback_cover_slots(cover_mask);
        self.end_encoder();
    }

    /// Lazy `Depth32Float` → `Depth32FloatStencil8` promotion (`VMMATE_GPU_LAZY_DEPTH=1`,
    /// default off). Conservative v1 (`samples == 1`, non-memoryless, `d12n`
    /// excluded). For A/B runs and tests.
    pub fn set_lazy_depth(&mut self, on: bool) {
        self.tbdr.lazy_depth.set_mode(if on {
            vmmate_gpucmd::lazydepth::Mode::On
        } else {
            vmmate_gpucmd::lazydepth::Mode::Off
        });
    }

    /// Cumulative lazy-depth counters (`created`, `stencil_clears_elided`, `upgraded` by cause).
    pub fn lazy_depth_stats(&self) -> vmmate_gpucmd::lazydepth::Stats {
        self.tbdr.lazy_depth.stats()
    }

    /// Current backing Metal `PixelFormat` of texture object `id` (for integration tests).
    pub fn texture_metal_format(&self, id: u32) -> Option<PixelFormat> {
        match self.objects.get(&id) {
            Some(Object::Texture(t, _)) => Some(t.format()),
            _ => None,
        }
    }
    /// The speculation counters since the last call (`tbdr`): stores avoided, misses, ...
    pub fn tbdr_spec_stats(&mut self) -> vmmate_gpucmd::tbdrspec::Stats {
        self.tbdr.take_spec_stats()
    }

    /// Textures the speculation policy knows whose storage is purgeable now (`tbdr`).
    pub fn tbdr_spec_purged(&self) -> usize {
        self.tbdr.spec_purged()
    }

    /// `VMMATE_GPU_PASSCHECK=1` (see `check`): Presents compared and how many differed.
    pub fn passcheck(&self) -> Option<(u64, u64)> {
        self.check.as_ref().map(|c| (c.compared, c.differ))
    }

    /// The completeness counters (shared): what [`Executor::publish_live`] and each error
    /// update, for a stats writer that never takes the executor's lock.
    pub fn live_counts(&self) -> Arc<LiveCounts> {
        self.live.clone()
    }

    /// Publishes the totals the stats line reads into [`Executor::live_counts`]: relaxed
    /// stores of counters kept anyway (no lock, no clock, no allocation), once per drain.
    pub fn publish_live(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let (s, l) = (&self.stats, &*self.live);
        l.commands.store(s.commands, Relaxed);
        l.draws.store(s.draws, Relaxed);
        l.presents.store(s.presents, Relaxed);
        l.errors.store(s.errors, Relaxed);
        l.indirect_dropped.store(s.indirect_dropped, Relaxed);
        l.indirect_splits.store(s.indirect_splits, Relaxed);
        l.gpu_hangs.store(s.gpu_hangs, Relaxed);
        let (dxbc, dxil, append) = self.shaders.failed_now();
        l.xlate_fail_dxbc.store(dxbc, Relaxed);
        l.xlate_fail_dxil.store(dxil, Relaxed);
        l.xlate_fail_append.store(append, Relaxed);
    }

    /// Route errors to `hook` instead of stderr.
    pub fn set_error_hook(&mut self, hook: ErrorHook) {
        self.hook = Some(hook);
    }

    /// Debugging (`dump`, docs/designs/d3d12-ue3-pass-readback.md): copy the outputs of
    /// the request's pass and dispatch windows of frame `frame` (0-based Present count)
    /// when each event ends, and write them with the frame's event list and command log
    /// into `prefix`/`parts` (opened without following links) at that frame's Present,
    /// which then waits for the GPU. The dump is dropped once written.
    pub fn set_dump(
        &mut self,
        prefix: std::path::PathBuf,
        parts: Vec<String>,
        frame: u64,
        req: DumpRequest,
    ) {
        let room = self
            .device
            .recommended_max_working_set_size()
            .saturating_sub(self.device.current_allocated_size() as u64);
        self.dump = Some(dump::Dump::new(
            prefix,
            parts,
            frame,
            req,
            self.stats.presents,
            room,
        ));
    }

    /// Whether a dump is armed and not yet written or dropped.
    pub fn dump_armed(&self) -> bool {
        self.dump.is_some()
    }

    /// Whether the frame being recorded is the dumped one. Only then are pass merging,
    /// deferred stores, sinking clears, resolve hints and tessellation hoisting off (the
    /// switch happens at the Present before it), so the frames the dumped one builds on,
    /// its history, render as they do unarmed.
    pub(crate) fn dumping(&self) -> bool {
        self.dump.as_ref().is_some_and(|d| d.tracing())
    }

    /// This executor's GPU as the producer's capability answers need it (protocol 1.22
    /// hello, `Consumer::publish_hello`; docs/designs/b3-dx12-ue5.md §5): asked from the
    /// device, never assumed from the chip we test on.
    pub fn gpu_hello(&self) -> vmmate_gpucmd::GpuHello {
        use vmmate_gpucmd::hello_flags as f;
        let c = self.device.gpu_caps();
        let mut flags = 0;
        for (on, bit) in [
            (c.metal3, f::METAL3),
            (c.metal4, f::METAL4),
            (c.raytracing, f::RAYTRACING),
            (c.unified_memory, f::UNIFIED_MEMORY),
            (c.read_write_tier2, f::READ_WRITE_TIER2),
            // transfer.rs copies overlapping regions of one resource through staging
            (true, f::COPY_OVERLAP),
            // MTLGPUFamilyMac2 = 2002
            (self.device.supports_family(2002), f::MAC2),
            (self.atomic64(), f::ATOMIC64),
            (
                self.raster && selftest::depth_test_bounds(&self.device),
                f::DEPTH_BOUNDS,
            ),
            (self.raster, f::RASTER_ORDER),
            (tiled::supported(&self.device), f::PLACEMENT_SPARSE),
            (self.root_fill_ready(), f::INDIRECT_ROOTS),
            (self.lanes.is_some(), f::ASYNC_COMPUTE),
        ] {
            if on {
                flags |= bit;
            }
        }
        flags |= d12n::glue::hello_flags12(
            d12n::glue::hello_bit(
                self.n12.is_some() || self.n12_probe.is_some(),
                d12n::glue::PSO12_BUILDS,
                d12n::glue::hello_on(vmmate_brand::var("VMMATE_D3D12_MTL4_HELLO").ok().as_deref()),
            ),
            self.n12_stamps_ok(),
            d12n::glue::workers_n() > 0,
            self.lanes.is_some()
                && d12n::glue::cqueue_on(
                    vmmate_brand::var("VMMATE_D3D12_MTL4_CQUEUE")
                        .ok()
                        .as_deref(),
                ),
        );
        vmmate_gpucmd::GpuHello {
            apple_family: c.apple_family,
            flags,
            working_set: self.device.recommended_max_working_set_size(),
            max_buffer: self.device.max_buffer_length(),
        }
    }

    /// Whether ulong atomics apply: `next` caps mode and this GPU passed the self-test
    /// ([`selftest::atomic64`]; not run in the default mode).
    pub fn atomic64(&self) -> bool {
        self.caps_next && selftest::atomic64(&self.device)
    }

    /// Tests: the `VMMATE_D3D12_CAPS=next` behaviour without the environment variable.
    pub fn set_caps_next(&mut self, on: bool) {
        self.caps_next = on;
    }

    /// Tests: the `VMMATE_D3D12_RASTER=1` behaviour without the environment variable
    /// (raster order is process-wide: [`vmmate_dxil::msl::set_raster_order`]).
    pub fn set_raster(&mut self, on: bool) {
        self.raster = on;
        self.bind.view_arrays = on;
        vmmate_dxil::msl::set_raster_order(on);
    }

    /// Tests: typed buffer views take the address path (heap records carry the DXGI format,
    /// docs/designs/b3-dx12-ue5.md §11.2) even where Metal could make a texture buffer, so the
    /// helpers' decode can be compared with Metal's.
    pub fn force_typed_address_path(&mut self, on: bool) {
        self.typed_address_all = on;
    }

    /// Tests: the A8 border remap on or off whatever `VMMATE_A8_BORDER` says, for samplers
    /// created from now on (a sampler's twin is made at CreateSampler).
    pub fn force_a8_border_remap(&mut self, on: bool) {
        self.a8_border = on;
    }

    /// Bytes the Metal device has allocated (`currentAllocatedSize`).
    pub fn device_allocated_size(&self) -> u64 {
        self.device.current_allocated_size() as u64
    }

    /// Time first uses of render pipelines spent building or waiting for them, microseconds
    /// (the profile's kick split, FC1).
    pub fn first_use_us(&self) -> u64 {
        self.pipelines.build_us
    }

    /// The pipeline first uses recorded since the last call, and how many did not fit (FC1,
    /// `vmmate_metal::timing` on).
    pub fn take_pipe_records(&mut self) -> (Vec<pipeline::PipeRecord>, u64) {
        self.pipelines.take_records()
    }

    /// Test knob: blocks until the prewarm workers have no job queued or building, their
    /// counters included (false after 20 s).
    #[doc(hidden)]
    pub fn wait_prewarm_idle(&self) -> bool {
        self.prewarm
            .as_ref()
            .is_none_or(|p| p.wait_idle(std::time::Duration::from_secs(20)))
    }

    /// Prewarm jobs queued or building now, and the most at once since the last call (FC1).
    pub fn prewarm_queue(&self) -> (u64, u64) {
        self.prewarm
            .as_ref()
            .map_or((0, 0), prewarm::Prewarm::take_queue_depth)
    }

    pub fn stats(&self) -> Stats {
        let mut s = self.stats;
        (s.shaders_compiled, s.shader_translate_us) = self.shaders.translated_now();
        s.shader_cache_hits = self.shaders.hits;
        s.shader_compile_us = self.shaders.msl_compile_us();
        [
            s.air_libs,
            s.air_lib_us,
            s.air_saved_us,
            s.air_fallbacks,
            s.air_load_failures,
            s.air_selftest,
        ] = air::totals();
        [
            s.lib_exec,
            s.lib_exec_us,
            s.lib_worker,
            s.lib_worker_us,
            s.lib_fast,
        ] = self.shaders.lib_counts();
        let x = vmmate_xlate::COUNTERS.snapshot();
        s.xlate_jobs = x.jobs;
        s.xlate_inline = x.inline;
        s.xlate_stolen = x.stolen;
        s.xlate_waits = x.waits;
        s.xlate_wait_us = x.wait_us;
        s.xlate_timeouts = x.timeouts;
        s.xlate_cache_hits = x.cache_hits;
        s.xlate_cache_misses = x.cache_misses;
        s.xlate_cache_bad = x.cache_bad;
        s.xlate_cache_writes = x.cache_writes;
        s.xlate_cache_write_drops = x.cache_write_drops;
        s.pipeline_build_us = self.pipelines.build_us;
        s.pipelines_built = self.pipelines.built;
        s.pipeline_cache_hits = self.pipelines.hits;
        s.buffer_reuses = self.pool.reused;
        s.buffer_pin_refusals = self.pool.pin_refusals;
        s.indirect_root_buffers = self.indirect.roots.registered() as u64;
        s.buffers_created = vmmate_metal::buffers_created();
        s.restrides = self.bind.restride_stats();
        s.upload_ring_bytes = self.bind.ring.bytes;
        s.upload_ring_chunks = self.bind.ring.made;
        s.records_sent = self.bind.records_sent;
        s.cb_binds = self.bind.cb_binds;
        s.cb_pad_binds = self.bind.cb_pad_binds + self.compute.cb_pad_binds;
        s.cb_pad_bytes = self.bind.cb_pad_bytes + self.compute.cb_pad_bytes;
        s.a8_border_conflicts = self.bind.a8_border_conflicts;
        s.ib_bounds_queries = self.bind.ib_bounds_queries;
        s.ib_indices_scanned = self.bind.ib_indices_scanned;
        s.record_declares = self.bind.record_declares();
        s.prewarm_ready = self.pipelines.prewarm_ready;
        s.prewarm_waited = self.pipelines.prewarm_waited;
        s.compile_waits = self.pipelines.compile_waits;
        s.pipe_lib_wait_us = self.pipelines.lib_us;
        s.pipe_fallbacks = self.pipelines.fallbacks;
        s.guess_taken = self.pipelines.guess_taken;
        let l = self.lookahead_totals();
        s.lookahead_scans = l.scans;
        s.lookahead_records = l.records;
        s.lookahead_draws = l.draws;
        s.lookahead_started = l.started;
        s.lookahead_ready = l.ready;
        s.lookahead_waited = l.waited;
        s.lookahead_taken_over = l.taken_over;
        s.lookahead_wasted = l.wasted;
        s.lookahead_failures = l.failures;
        s.lookahead_known = l.known;
        s.lookahead_unresolved = l.unresolved;
        s.lookahead_unsupported = l.unsupported;
        s.lookahead_restarts = l.restarts;
        s.lookahead_ahead_creates = l.ahead_creates;
        s.lookahead_ahead_create_stops = l.ahead_create_stops;
        s.pipe_exec_builds = l.exec_builds;
        s.pipe_max_build_us = l.max_build_us;
        s.pipe_max_wait_us = l.max_wait_us;
        s.mesh_indirect_dropped = self.kernels.as_ref().map_or(0, |k| k.mesh_drops());
        s.indirect_work_dropped = self.indirect.work_drops();
        s.prewarm_boosts = prewarm::BOOSTS.load(std::sync::atomic::Ordering::Relaxed);
        if let Some(p) = &self.prewarm {
            let c = &p.counters;
            s.prewarm_entries = c.entries.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_built = c.built.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_build_us = c.build_us.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_workers = c.workers.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_hints = c.hints.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_hints_dropped = c.hints_dropped.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_taken_over = c.taken_over.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_translate_timeouts = c
                .translate_timeouts
                .load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_create_jobs = c.create_jobs.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_create_built = c.create_built.load(std::sync::atomic::Ordering::Relaxed);
            s.prewarm_create_us = c.create_us.load(std::sync::atomic::Ordering::Relaxed);
            s.guesses = c.guesses.load(std::sync::atomic::Ordering::Relaxed);
            s.guess_wasted = self
                .pipelines
                .guesses_wasted(c.guess_built.load(std::sync::atomic::Ordering::Relaxed));
        }
        if let Some(m) = &self.pipelines.mtl4 {
            let c = &m.counters;
            let ld =
                |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
            s.pipe_parts = ld(&c.parts);
            s.pipe_unspec_builds = ld(&c.unspec_builds);
            s.pipe_unspec_us = ld(&c.unspec_us);
            s.pipe_unspec_failures = ld(&c.unspec_failures);
            s.pipe_specialised = ld(&c.specialised);
            s.pipe_specialise_us = ld(&c.specialise_us);
            s.pipe_spec_failures = ld(&c.spec_failures);
            s.pipe_full_builds = ld(&c.full_builds);
            s.pipe_bases_queued = ld(&c.bases_queued);
            s.pipe_base_ready = ld(&c.draw_specialised);
            s.pipe_first_bases = ld(&c.first_bases);
        }
        if let Some(w) = &self.warm {
            let w = w.stats();
            s.keepalive_spins = w.spins;
            s.keepalive_gpu_us = w.spin_us;
            s.keepalive_locked_pauses = w.locked_pauses;
            s.keepalive_gap_us = w.gap_us;
            s.keepalive_gated = w.gated;
        }
        s
    }

    /// A Present reached something the user can see: the keep-alive (if switched on)
    /// starts at the first one and keeps the GPU clock up while they continue.
    fn warm_present(&mut self) {
        if !self.warm_tried {
            self.warm_tried = true;
            if let Some(mode) = warm::configured() {
                match warm::Warmer::start(&self.device, self.event.retained(), mode) {
                    Ok(w) => {
                        // what is in flight already counts
                        w.note_commit(self.serial);
                        self.warm = Some(w);
                    }
                    Err(e) => eprintln!("vmmate-gpu: keep-alive off: {e}"),
                }
            }
        }
        if self.warm.as_ref().is_some_and(|w| w.failed()) {
            self.warm = None;
        }
        if let Some(w) = &self.warm {
            w.note_present();
        }
    }

    /// Records this executor's pipelines into `<dir>/<pid>-<n>.vpm` (None: no record) and
    /// prewarms from `seed` (None: no prewarm), regardless of the environment (tests and
    /// A/B benchmarks). Takes effect for shaders and layouts created afterwards.
    pub fn set_pipeline_manifest(
        &mut self,
        dir: Option<&std::path::Path>,
        seed: Option<&vmmate_gpucmd::manifest::Manifest>,
    ) {
        self.record = dir.map(prewarm::Recorder::for_dir);
        self.prewarm =
            seed.map(|m| prewarm::with_seed(&self.device, m, self.pipelines.mtl4.clone()));
    }

    /// Test knob: which `CreateHeap` heaps get Metal memory (0 none, 1 textures, 2 all;
    /// `VMMATE_PLACED_HEAPS`).
    #[doc(hidden)]
    pub fn set_placed_heaps(&mut self, mode: u8) {
        self.placed_heaps = mode;
    }

    /// Test knob: the stream's placement heap caps (live heaps, live bytes).
    #[doc(hidden)]
    pub fn set_heap_caps(&mut self, heaps: u64, bytes: u64) {
        self.heap_budget = Arc::new(bind::HeapBudget::new(heaps, bytes));
    }

    /// Test knob: skip-draw-instead-of-wait (`VMMATE_SKIP_DRAW`) and its budget.
    #[doc(hidden)]
    pub fn set_skip_draw(&mut self, on: bool, budget_us: u64) {
        self.skip = prewarm::SkipDraw::new(on, Some(&budget_us.to_string()));
    }

    /// Test knob: Metal 4 specialised pipelines (`VMMATE_MTL4_PIPELINES`) for pipelines built
    /// from now on (a prewarm made before keeps its own); false when `on` and this system has no
    /// MTL4Compiler.
    #[doc(hidden)]
    pub fn set_mtl4_pipelines(&mut self, on: bool) -> bool {
        // a prewarm and its workers hold the pipes they were made with: keep those
        if on && self.pipelines.mtl4.is_some() {
            return true;
        }
        self.pipelines.mtl4 = on
            .then(|| pipeline::Mtl4Pipes::with_compiler(&self.device))
            .flatten();
        if let Some(m) = &self.pipelines.mtl4 {
            m.set_first_base(self.pairing.is_some());
        }
        self.pipelines.mtl4.is_some() == on
    }

    /// Test knob: start-up pipelines (`VMMATE_STARTUP_PIPELINES`) from now on: create-time guesses
    /// and first-pairing Metal 4 bases while the start-up phase lasts, and worker failures rebuilt by
    /// the draw.
    #[doc(hidden)]
    pub fn set_startup_pipelines(&mut self, on: bool) {
        self.pipes = on;
        self.pipelines.rebuild_failed = on;
        self.pairing = (on && !self.startup.ended()).then(|| {
            Box::new(vmmate_gpucmd::startpipe::Pairing::new(
                vmmate_gpucmd::startpipe::MAX_GUESSES,
            ))
        });
        self.guess_wait.clear();
        if let Some(m) = &self.pipelines.mtl4 {
            m.set_first_base(self.pairing.is_some());
        }
    }

    /// Test knob: the compile lookahead (`VMMATE_COMPILE_LOOKAHEAD`) from now on: the pipelines of
    /// the draws queued in the ring ahead of the executor are built on the prewarm workers.
    #[doc(hidden)]
    pub fn set_compile_lookahead(&mut self, on: bool) {
        self.switch_lookahead(on);
    }

    /// Test knob: restride arenas (`VMMATE_RESTRIDE_ARENA`) for the draws from now on.
    #[doc(hidden)]
    pub fn set_restride_arena(&mut self, on: bool) {
        self.bind.restride_arena = on;
    }

    /// Test knob: zero reads past a vertex buffer's end (`VMMATE_ROBUST_VERTEX`) for the draws
    /// from now on.
    #[doc(hidden)]
    pub fn set_robust_vertex(&mut self, on: bool) {
        self.bind.robust_vertex = on;
    }

    /// Test knob: create-ahead (`VMMATE_CREATE_AHEAD`) from now on, with the lookahead on.
    #[doc(hidden)]
    pub fn set_create_ahead(&mut self, on: bool) {
        let on = on && self.lookahead.on;
        if on && !self.lookahead.create_ahead {
            // the cursor may be past creates that never ran: the next scan starts over
            self.lookahead.restart_ahead();
        }
        self.lookahead.create_ahead = on;
    }

    /// Test knob: translate the shaders created from now on on the xlate pool
    /// (`VMMATE_XLATE_POOL`) or inline.
    #[doc(hidden)]
    pub fn set_xlate_pool(&mut self, on: bool) {
        self.shaders.pool = Some(on);
    }

    /// Test knob: every pool translation of a shader created from now on first sleeps `delay`
    /// (a translation that is surely still running when the drain that created it ends).
    #[doc(hidden)]
    pub fn set_xlate_pool_delay(&mut self, delay: std::time::Duration) {
        self.shaders.pool_delay = Some(delay);
    }

    /// Test knob: create-time compiles (`VMMATE_PREWARM_CREATE`).
    #[doc(hidden)]
    pub fn set_prewarm_create(&mut self, on: bool) {
        let dev = &self.device;
        self.prewarm
            .get_or_insert_with(|| prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone()))
            .set_create(on);
    }

    /// Test knob: create-time library compiles on the library lane (`VMMATE_COLD_COMPILE`,
    /// docs/designs/cold-compile.md).
    #[doc(hidden)]
    pub fn set_cold_compile(&mut self, on: bool) {
        let dev = &self.device;
        self.prewarm
            .get_or_insert_with(|| prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone()))
            .set_cold(on);
    }

    /// The `cold-compile:` line's totals now (tests).
    #[doc(hidden)]
    pub fn cold_compile_totals(&self) -> vmmate_gpucmd::coldcompile::Totals {
        self.cold_totals()
    }

    /// Test knob: the prewarm hint caps (pipelines, compute shaders; the defaults
    /// are the manifest's MAX_PIPELINES / MAX_COMPUTES).
    #[doc(hidden)]
    pub fn set_prewarm_hint_caps(&mut self, pipelines: usize, computes: usize) {
        let dev = &self.device;
        self.prewarm
            .get_or_insert_with(|| prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone()))
            .set_caps(pipelines, computes);
    }

    /// Writes the pipeline manifest now (it is written every few seconds while it grows,
    /// and when the executor goes).
    pub fn flush_pipeline_manifest(&mut self) {
        if let Some(r) = self.record.as_mut() {
            r.flush(true);
        }
    }

    /// Switches the keep-alive on with `spin_us` per spin regardless of the environment
    /// (tests and A/B benchmarks); `None` stops it.
    pub fn set_keepalive(&mut self, spin_us: Option<u32>) -> Result<(), String> {
        self.set_keepalive_mode(spin_us.map(|spin_us| warm::WarmMode {
            spin_us,
            auto: false,
        }))
    }

    /// [`Executor::set_keepalive`] with the mode (`auto`: behind the CPU-gap gate).
    pub fn set_keepalive_mode(&mut self, mode: Option<warm::WarmMode>) -> Result<(), String> {
        self.warm = None;
        self.warm_tried = true;
        if let Some(us) = mode {
            let w = warm::Warmer::start(&self.device, self.event.retained(), us)?;
            w.note_commit(self.serial);
            self.warm = Some(w);
        }
        Ok(())
    }

    pub fn last_error(&self) -> Option<&ExecError> {
        self.last_error.as_ref()
    }

    /// The ring error that stopped the executor, if any.
    pub fn stopped(&self) -> Option<RingError> {
        self.stopped
    }

    /// Live objects in the table.
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Distinct shaders compiled (or failed) so far.
    pub fn shader_cache_len(&self) -> usize {
        self.shaders.len()
    }

    pub fn pipeline_cache_len(&self) -> usize {
        self.pipelines.len()
    }

    fn report(&mut self, e: ExecError) {
        // a zero texture's bounded wait timed out (VMMATE_GPU_SYNC_TIMEOUT): a miss like a sync's
        if std::mem::take(&mut self.bind.zero_textures.missed) {
            self.note_hang();
        }
        self.stats.errors += 1;
        self.live.kinds[e.kind()].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match &mut self.hook {
            Some(h) => h(&e),
            None if self.logged < LOG_LIMIT => {
                self.logged += 1;
                eprintln!("vmmate-gpu: {e}");
            }
            None => {}
        }
        self.last_error = Some(e);
    }

    /// [`Executor::drain_mut`] with a read-only upload heap: `Readback` commands fail
    /// (reported as errors; the producer then reads the zeros it left in the range).
    pub fn drain(
        &mut self,
        consumer: &mut Consumer,
        heap: &[u8],
        sink: &mut dyn FnMut(&Frame<'_>),
    ) -> Result<u64, RingError> {
        self.drain_heap(consumer, Heap::Ro(heap), &mut present::FnSink(sink))
    }

    /// Executes every command available in the ring, then commits the batch (no wait).
    /// `heap` is the upload heap `Data::Heap` ranges index into (empty if unused), and
    /// where `Readback` writes (the producer owns a readback range until the fence after
    /// it completes, so nothing else touches it meanwhile); `sink` receives each presented
    /// frame. Returns the number of commands executed.
    ///
    /// Fences are asynchronous: each is signalled (ring `completed_fence`) once the GPU
    /// has finished the work before it, checked at the end of every drain (and by
    /// [`Executor::poll_fences`]). A drain that finds the ring empty while fences are
    /// pending (a producer kicking again because it waits for one) blocks until the
    /// oldest completes, up to [`FENCE_WAIT`].
    ///
    /// Errors in single commands are reported and skipped; a ring (framing) error stops
    /// the executor: this and every later call return it.
    pub fn drain_mut(
        &mut self,
        consumer: &mut Consumer,
        heap: &mut [u8],
        sink: &mut dyn FnMut(&Frame<'_>),
    ) -> Result<u64, RingError> {
        self.drain_heap(consumer, Heap::rw(heap), &mut present::FnSink(sink))
    }

    /// [`Executor::drain_mut`] with a [`Sink`] that may take Presents on the GPU
    /// ([`Target::Gpu`]: zero-copy into its memory, published asynchronously).
    pub fn drain_with(
        &mut self,
        consumer: &mut Consumer,
        heap: &mut [u8],
        sink: &mut dyn Sink,
    ) -> Result<u64, RingError> {
        self.drain_heap(consumer, Heap::rw(heap), sink)
    }

    fn drain_heap(
        &mut self,
        consumer: &mut Consumer,
        mut heap: Heap<'_>,
        sink: &mut dyn Sink,
    ) -> Result<u64, RingError> {
        if let Some(e) = self.stopped {
            return Err(e);
        }
        let _pool = Pool::new();
        // only producer memory mapped read-write may back a no-copy MTLBuffer
        self.heap_writable = matches!(heap, Heap::Rw(..));
        if !self.check_init {
            self.check_init = true;
            self.check = check::Check::from_env();
        }
        let mut n = 0u64;
        let started = std::time::Instant::now();
        let (compiled_before, built_before) = (self.shaders.compiled, self.pipelines.built);
        // compile lookahead: the records ahead of this consumer are readable for the length of
        // this drain; shortly after a first use missed the cache the drain starts with a scan
        if self.lookahead.on {
            // SAFETY: the ring mapping outlives `consumer`, which this drain holds until the handle
            // is cleared below, and the handle is used on this thread only, the one driving it.
            let ring = unsafe { consumer.peek_ring() };
            match self
                .lookahead
                .begin_drain(ring, heap.parts(), consumer.position())
            {
                Ok(true) => self.look_ahead(None),
                Ok(false) => {}
                Err(e) => {
                    consumer.fail(e);
                    self.stopped = Some(e);
                    self.report(ExecError::Ring(e));
                    return Err(e);
                }
            }
        }
        let result = loop {
            let at = consumer.position();
            let fence = match consumer.next_any() {
                None => break Ok(n),
                Some(Err(Error::Ring(e))) => {
                    self.stopped = Some(e);
                    self.report(ExecError::Ring(e));
                    break Err(e);
                }
                Some(Err(Error::Decode(e))) => {
                    self.stats.decode_errors += 1;
                    // a record that did not decode may have been an ExecuteIndirect gate: the
                    // next command, if indirect, runs nothing (fails closed); any other clears
                    self.indirect.count = Some(exec::indirect::Pending::Refused);
                    self.report(ExecError::Decode(e));
                    continue;
                }
                Some(Ok(cmd)) => {
                    // a held Execute12 (S6 coalescing) runs before any other record; the 1.39
                    // records decide for themselves (exec_ext12)
                    if !matches!(
                        cmd,
                        Any::Ext(
                            Ext::Execute12 { .. }
                                | Ext::ListClosed { .. }
                                | Ext::AllocReset { .. }
                                | Ext::RootSig12 { .. }
                                | Ext::Pso12 { .. }
                                | Ext::Va12 { .. }
                        )
                    ) && let Err(e) = self.flush_exec12()
                    {
                        self.report(e);
                    }
                    if !matches!(
                        cmd,
                        Any::Core(
                            vmmate_gpucmd::Cmd::Present { .. } | vmmate_gpucmd::Cmd::Fence { .. }
                        )
                    ) {
                        self.writes += 1;
                    }
                    // a create the compile lookahead ran ahead (`VMMATE_CREATE_AHEAD=1`) is
                    // taken, not run again: one compare per record while one is queued
                    let ran = match self.lookahead.ran.front() {
                        Some(r) if r.at <= at => match self.lookahead.take_ran(at, &cmd) {
                            Some(result) => Some(result),
                            None => {
                                let e = RingError::BadRecord;
                                consumer.fail(e);
                                self.stopped = Some(e);
                                self.report(ExecError::Ring(e));
                                break Err(e);
                            }
                        },
                        _ => None,
                    };
                    n += 1;
                    self.stats.commands += 1;
                    if let Some(d) = self.dump.as_mut()
                        && d.tracing()
                    {
                        let mut line = dump::command_line(&cmd);
                        if let Any::Core(vmmate_gpucmd::Cmd::SetVertexBuffers { buffers, .. }) =
                            &cmd
                        {
                            for vb in buffers.iter() {
                                if let Some(Object::Buffer(b)) = self.objects.get(&vb.buffer) {
                                    let mut w = [0u8; 64];
                                    let n = (b.len as usize).min(64);
                                    let _ = b.buffer.read(
                                        vb.offset as usize,
                                        &mut w[..n.min(
                                            (b.len as usize).saturating_sub(vb.offset as usize),
                                        )],
                                    );
                                    let f: Vec<f32> = w
                                        .chunks(4)
                                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                        .collect();
                                    line = format!("{line} VB{}(len {}): {f:?}", vb.buffer, b.len);
                                }
                            }
                        }
                        if let Any::Core(vmmate_gpucmd::Cmd::SetState { state }) = &cmd {
                            for id in [state.vs, state.ps] {
                                if let Some(Object::Shader(c)) = self.objects.get(&id)
                                    && let Some(s) = c.try_get()
                                {
                                    line = format!("{:016x} {line}", s.bytecode_hash());
                                }
                            }
                            if let Some(Object::Rasterizer(r)) = self.objects.get(&state.rasterizer)
                            {
                                line = format!("{line} RASTER[{r:?}]");
                            }
                            if let Some(Object::Blend(b)) = self.objects.get(&state.blend) {
                                line = format!("{line} BLEND[{:?}]", b.targets[0]);
                            }
                            if let Some(Object::InputLayout(l)) =
                                self.objects.get(&state.input_layout)
                            {
                                let e: Vec<String> = l
                                    .elements
                                    .iter()
                                    .map(|e| {
                                        format!(
                                            "{}{} fmt{} slot{} off{} step{}",
                                            e.semantic,
                                            e.index,
                                            e.format.0,
                                            e.slot,
                                            e.offset,
                                            e.step
                                        )
                                    })
                                    .collect();
                                line = format!("{line} LAYOUT[{}]", e.join("; "));
                            }
                        }
                        d.trace(line);
                    }
                    if let Some(c) = self.check.as_mut() {
                        c.exec(cmd, heap.bytes());
                    }
                    if self.er1_active() {
                        self.er1.tracker.observe(&cmd);
                        self.er1.indirect = match cmd {
                            Any::Ext(
                                Ext::DrawIndirect { buffer, .. }
                                | Ext::DrawIndexedIndirect { buffer, .. },
                            ) => Some(buffer),
                            _ => None,
                        };
                    }
                    // CB-PAD: the last command's grow requests, before this one (Ext included)
                    self.grow_pending();
                    let presented = match cmd {
                        Any::Core(vmmate_gpucmd::Cmd::Present { texture, .. }) => Some(texture),
                        _ => None,
                    };
                    // a record lane 1 cannot run ends its compute segment there (`lanes`)
                    if self.lanes.is_some() {
                        self.lane_check(vmmate_gpucmd::Command::opcode(&cmd));
                    }
                    // an ExecuteIndirect count gate holds for the indirect command right after it
                    if !matches!(
                        cmd,
                        Any::Ext(
                            Ext::IndirectCount { .. }
                                | Ext::DrawIndirect { .. }
                                | Ext::DrawIndexedIndirect { .. }
                                | Ext::DispatchIndirect { .. }
                        )
                    ) {
                        self.indirect.count = None;
                    }
                    // Flush any deferred G-COVER pass with Load::Clear before non-pass-state
                    // commands (including TB2 spec_pre/spec_pre_ext, QueueLane, ResolveSubresource).
                    if self.has_deferred_pass_clears() {
                        match &cmd {
                            Any::Core(c) => self.flush_deferred_pass_clears_core(c),
                            Any::Ext(c) => self.flush_deferred_pass_clears_ext(c),
                        }
                    }
                    let r = match cmd {
                        Any::Core(
                            vmmate_gpucmd::Cmd::Draw { .. }
                            | vmmate_gpucmd::Cmd::DrawIndexed { .. },
                        )
                        | Any::Ext(
                            Ext::Dispatch { .. }
                            | Ext::DispatchIndirect { .. }
                            | Ext::DispatchMesh { .. }
                            | Ext::DrawAuto
                            | Ext::DrawIndirect { .. }
                            | Ext::DrawIndexedIndirect { .. },
                        ) if self.removed() => Ok(None),
                        Any::Ext(
                            c @ (Ext::QueueLane { .. }
                            | Ext::LaneSignal { .. }
                            | Ext::LaneWait { .. }),
                        ) => {
                            let r = self.exec_lane(c);
                            // Post-exec: `exec_lane` may flush held clears before switching lanes.
                            self.clearelide_post_ext(&c);
                            r.map(|()| None)
                        }
                        Any::Core(cmd) => {
                            self.spec_pre(&cmd, cmd.opcode());
                            let r = match ran {
                                Some(result) => {
                                    self.exec_prologue(cmd);
                                    result.map(|()| None)
                                }
                                None => self.exec(cmd, heap.bytes(), sink),
                            };
                            // Post-exec: runs AFTER `exec_prologue` flushes any held clears so a
                            // writing command that flushed a held clear cannot leave it marked clean.
                            self.clearelide_post_core(&cmd);
                            r
                        }
                        Any::Ext(Ext::ResolveSubresource {
                            dst,
                            dst_subresource,
                            src,
                            src_subresource: 0,
                            format,
                        }) if self.resolve_fits(dst, dst_subresource, src, format) => {
                            // the resolve wrote dst: a held discard of it is void (and any
                            // other Ext ends held discards, as below)
                            self.tbdr.held_discards.clear();
                            self.tbdr.hint = None;
                            self.tbdr
                                .pg_barrier(vmmate_gpucmd::passgraph::Barrier::Encoder);
                            self.spec_folded_resolve(dst);
                            if self.tbdr.clear_elide.enabled() {
                                self.clearelide_invalidate_obj(dst);
                            }
                            Ok(None)
                        }
                        Any::Ext(cmd) => {
                            if let Ext::ResolveSubresource { .. } = cmd {
                                self.tbdr.hint = None; // (Ext::ResolveHint: void here)
                            }
                            self.tbdr.note_op(cmd.opcode());
                            self.tbdr.pg_ext(&cmd);
                            self.spec_pre_ext(&cmd, cmd.opcode());
                            if let Ext::SetUnorderedAccessViews {
                                stage: vmmate_gpucmd::cmd::ShaderStage::Compute,
                                start_slot,
                                views,
                                ..
                            } = cmd
                            {
                                let v: Vec<u32> = views.iter().collect();
                                self.track_compute(true, start_slot, &v);
                            }
                            if let Ext::SetUnorderedAccessViews {
                                stage: vmmate_gpucmd::cmd::ShaderStage::Pixel,
                                start_slot,
                                views,
                                ..
                            } = cmd
                            {
                                let v: Vec<u32> = views.iter().collect();
                                self.track_pixel_uavs(start_slot, &v);
                            }
                            // (hints touch no attachment: held clears stay held)
                            if !matches!(
                                cmd,
                                Ext::PrewarmPipeline { .. }
                                    | Ext::PrewarmCompute { .. }
                                    | Ext::Discard { .. }
                                    | Ext::ResolveHint { .. }
                                    | Ext::UavCounter { .. }
                                    | Ext::Timestamp { .. }
                                    | Ext::DepthBounds { .. }
                                    | Ext::ListClosed { .. }
                                    | Ext::AllocReset { .. }
                                    | Ext::RootSig12 { .. }
                                    | Ext::Pso12 { .. }
                                    | Ext::Va12 { .. }
                                    | Ext::VertexBufferSizes { .. }
                                    | Ext::Occlusion(
                                        vmmate_gpucmd::occlusion::Occlusion::Begin { .. }
                                            | vmmate_gpucmd::occlusion::Occlusion::End { .. }
                                    )
                            ) {
                                if !self.ext_clears_may_pass(&cmd) {
                                    if !self.held_clears.is_empty() {
                                        self.tbdr.note_flush(cmd.opcode());
                                    }
                                    self.flush_clears_with(crate::tbdr::FlushClass::of_op(
                                        cmd.opcode(),
                                    ));
                                }
                                let keep_discards = self.persist_pass
                                    && self.pass.is_some()
                                    && matches!(
                                        cmd,
                                        Ext::SetGeometryShader { .. }
                                            | Ext::SetTessShaders { .. }
                                            | Ext::SetComputeShader { .. }
                                            | Ext::IndirectCount { .. }
                                            | Ext::IndirectCall { .. }
                                            | Ext::IndirectCallEnd
                                            | Ext::BufferVa { .. }
                                    );
                                if !keep_discards {
                                    self.tbdr.held_discards.clear();
                                }
                            }
                            let r = self.exec_ext(cmd, &mut heap);
                            self.spec_post_ext(&cmd);
                            // Post-exec: runs AFTER `flush_clears_with` + `exec_ext` so a
                            // writing Ext that flushed a held clear cannot leave it marked clean.
                            self.clearelide_post_ext(&cmd);
                            r.map(|()| None)
                        }
                    };
                    if let Some(t) = presented
                        && let Some(mut c) = self.check.take()
                    {
                        c.compare(self, t);
                        self.check = Some(c);
                    }
                    match r {
                        Ok(fence) => fence,
                        Err(e) => {
                            if let Some(d) = self.dump.as_mut()
                                && d.tracing()
                            {
                                d.trace(format!("  ERROR {e:?}"));
                            }
                            self.report(e);
                            None
                        }
                    }
                }
            };
            if let Some(v) = fence {
                self.signal(consumer, v);
            }
            if self.shaders.has_done() {
                self.shaders.take_done();
            }
        };
        if let Err(e) = self.flush_exec12() {
            self.report(e);
        }
        if self.tbdr.clear_elide.enabled() && self.n12_active() {
            self.tbdr.clear_elide.invalidate_all();
        }
        self.lookahead.end_drain(consumer.position());
        self.shaders.take_done();
        self.commit();
        if let Some(r) = self.record.as_mut() {
            r.flush(false);
        }
        let new_work =
            (self.shaders.compiled, self.pipelines.built) != (compiled_before, built_before);
        if new_work && shader::profiling() {
            let s = self.stats();
            eprintln!(
                "vmmate-gpu: drain on thread {:?}: {n} commands in {} us ({} new shaders, {} new pipelines); totals: {} shaders, translate {} us, newLibraryWithSource {} us (any thread), {} pipelines built in {} us",
                std::thread::current().id(),
                started.elapsed().as_micros(),
                self.shaders.compiled - compiled_before,
                self.pipelines.built - built_before,
                s.shaders_compiled,
                s.shader_translate_us,
                s.shader_compile_us,
                s.pipelines_built,
                s.pipeline_build_us,
            );
            if self.pipelines.mtl4.is_some() {
                eprintln!(
                    "vmmate-gpu: Metal 4 pipelines: {} parts, {} bases in {} us ({} failed), {} specialised in {} us ({} failed), {} classic, {} bases queued",
                    s.pipe_parts,
                    s.pipe_unspec_builds,
                    s.pipe_unspec_us,
                    s.pipe_unspec_failures,
                    s.pipe_specialised,
                    s.pipe_specialise_us,
                    s.pipe_spec_failures,
                    s.pipe_full_builds,
                    s.pipe_bases_queued,
                );
            }
        }
        self.n12_log(false);
        // A producer kicking with nothing new waits for a fence (a readback: it kicks until
        // the fence completes; blocking here keeps that loop from spinning).
        if n == 0
            && let Some(&(serial, _)) = self.pending.front()
            && self.event.wait(serial, FENCE_WAIT)
        {
            // The batch's earlier buffers ran before its signal; their status may lag.
            for (c, _) in self.early.iter().take_while(|(_, s)| *s <= serial) {
                let _ = c.wait_for(fences::GPU_WAIT);
            }
        }
        self.poll_fences(consumer);
        consumer.set_gpu_hung(self.gpu_hung());
        if self.removed() {
            consumer.set_gpu_removed();
        }
        result
    }

    /// Signals every pending fence whose work the GPU has finished. Never blocks.
    pub fn poll_fences(&mut self, consumer: &Consumer) {
        self.retire();
        while let Some(&(serial, value)) = self.pending.front()
            && serial <= self.completed
        {
            self.signal(consumer, value);
            self.pending.pop_front();
        }
    }

    /// Reports fence `value` complete (ring, and blocking waiters if async).
    fn signal(&self, consumer: &Consumer, value: u64) {
        consumer.signal_fence(value);
        if let Some(f) = &self.fences {
            f.completed.publish(value);
        }
    }

    /// Waits for all GPU work, then signals every pending fence.
    pub fn wait_idle(&mut self, consumer: &Consumer) {
        if self.has_deferred_pass_clears() {
            self.open_pass();
        }
        self.flush_clears();
        if let Err(e) = self.sync(cmd_op::FENCE, SyncCause::Other) {
            self.report(e);
        }
        self.poll_fences(consumer);
    }

    /// Fences still waiting for the GPU.
    pub fn pending_fences(&self) -> usize {
        self.pending.len()
    }

    /// The command buffer `serial` failed: the budget and the lost-GPU latch learn why.
    fn note_cb_failed(&mut self, serial: u64, msg: &str) {
        if self.tbdr.clear_elide.enabled() {
            self.tbdr.clear_elide.bump_epoch();
        }
        if cbbudget::is_watchdog_kill(msg) {
            self.cb_budget.killed(serial);
        }
        self.gpu_lost |= self.cb_budget.note_failed(msg);
        self.note_kill(msg);
        self.hang_changed();
    }

    /// `VMMATE_GPU_REMOVE_LATCH` (default on): the first watchdog kill of any of this
    /// executor's command buffers latches the GPU lost, and so the device removed
    /// ([`Self::removed`]), and counts toward the process's limit
    /// ([`cbbudget::note_process_kill`]). Counted as a hang; logged once.
    fn note_kill(&mut self, msg: &str) {
        if self.gpu_lost || !cbbudget::is_watchdog_kill(msg) || !cbbudget::remove_latch_on() {
            return;
        }
        self.gpu_lost = true;
        self.stats.gpu_hangs += 1;
        let (kills, latched) = cbbudget::note_process_kill();
        eprintln!(
            "vmmate-gpu: device removed after a GPU watchdog kill ({msg}); no more draws or dispatches run (VMMATE_GPU_REMOVE_LATCH=0 keeps running); kill {kills} of {} within {} s{}",
            cbbudget::remove_limit(),
            cbbudget::REMOVE_WINDOW.as_secs(),
            if latched {
                ": every device of this process removed for good (VMMATE_GPU_REMOVE_LIMIT)"
            } else {
                ": a device made from now on starts clean"
            }
        );
    }

    /// Whether the completion thread gave up on GPU work and removed the device.
    fn fence_lost(&self) -> bool {
        self.fences.as_ref().is_some_and(|f| f.timed_out())
    }

    /// The device is removed (`VMMATE_GPU_REMOVE_LATCH`): the GPU was lost or the watchdog
    /// killed one of this executor's command buffers, or the process reached its kill limit
    /// (`cbbudget::process_removed`, `VMMATE_GPU_REMOVE_LIMIT`). A fence whose work was given
    /// up on removes the device whatever the switch says, since the fence is never reported.
    /// Draws and dispatches are skipped from then on (the work that can hang the GPU again);
    /// copies, clears, fences, queries and presents still run, so no wait on the app side
    /// outlives the removal.
    fn removed(&self) -> bool {
        ((self.gpu_lost || cbbudget::process_removed()) && cbbudget::remove_latch_on())
            || self.fence_lost()
    }

    /// Advances `completed` from the event and drops finished command buffers (a failed
    /// buffer may never reach its signal: its status retires it, error reported).
    fn retire(&mut self) {
        if !self.gpu_lost && self.fence_lost() {
            self.gpu_lost = true;
            self.stats.gpu_hangs += 1;
            self.hang_changed();
        }
        self.completed = self.completed.max(self.event.signaled_value());
        while let Some((cb, serial)) = self.inflight.front() {
            let serial = *serial;
            let mut failed = false;
            // Under the switch a buffer the event already passed is polled too: a later
            // buffer's signal moves the event past a killed one, and its kill would go
            // unseen. One whose status still lags the event waits for the next retire, so
            // its status and GPU time are final when the budget reads them.
            // The remove latch polls them too (one `status` message each), for the same reason.
            let learn = cbbudget::progress_on() || cbbudget::remove_latch_on();
            // A dropped buffer is final at once, while work before it (a Metal 4 group) may
            // still run. The event counts, and it always gets there.
            if serial > self.completed {
                break;
            }
            // A late buffer signals the event too, and only its status says it was late.
            match cb.poll() {
                None => break,
                Some(Ok(())) => {}
                Some(Err(msg)) => {
                    if self.tbdr.clear_elide.enabled() {
                        self.tbdr.clear_elide.bump_epoch();
                    }
                    failed = learn;
                    if failed {
                        self.note_cb_failed(serial, &msg);
                    }
                    self.report(ExecError::Metal {
                        op: cmd_op::FENCE,
                        msg,
                    });
                }
            }
            self.completed = self.completed.max(serial);
            // completed (signalled or polled): its GPU time is final
            if let Some((cb, _)) = self.inflight.pop_front() {
                let s = cb.gpu_seconds();
                self.stats.gpu_us += (s * 1e6) as u64;
                if self.lanes_linked() {
                    self.lane0_ran(cb.gpu_times());
                }
                if !failed && cbbudget::progress_on() {
                    self.cb_budget.finished(serial, s);
                }
            }
        }
        // A batch is complete only once its earlier command buffers are (they ran first,
        // but nothing here relies on the queue completing in order).
        while let Some((p, serial)) = self.early.front() {
            match p.poll() {
                Some(r) => {
                    if let Err(msg) = r {
                        if self.tbdr.clear_elide.enabled() {
                            self.tbdr.clear_elide.bump_epoch();
                        }
                        self.note_kill(&msg);
                        self.report(ExecError::Metal {
                            op: cmd_op::FENCE,
                            msg,
                        });
                    }
                    if let Some((p, _)) = self.early.pop_front() {
                        self.stats.gpu_us += (p.gpu_seconds() * 1e6) as u64;
                        self.early_ran(&p);
                    }
                }
                None => {
                    self.completed = self.completed.min(serial - 1);
                    break;
                }
            }
        }
        self.lanes_retired();
        self.n12_retire();
        let lane = self.lanes.as_deref().map(lanes::Lanes::parked_queue);
        self.heaps.collect(self.release_serial(), &self.queue, lane);
        if let Some(s) = &self.so_serial {
            s.releaser().release(self.completed);
        }
        // the GPU finished work past the hang: waits block again
        if self.gpu_hung.is_some_and(|(at, _)| self.completed > at) {
            self.gpu_hung = None;
            self.hang_changed();
        }
        let cut = self.loop_hits.collect(self.completed);
        if cut != 0 {
            self.stats.loop_budget_hits += cut;
            vmmate_bstats::unix::add(vmmate_bstats::col::LOOP_BUDGET_HITS, cut);
        }
    }

    /// Drops `value` once the GPU has finished every command encoded so far (held clears
    /// encoded and the open batch committed for that).
    fn release_after_gpu(&mut self, value: Box<dyn Send>) {
        // held (folded) clears may write what `value` keeps: encoded first
        if !self.held_clears.is_empty() {
            self.flush_clears();
        }
        if self.gpu_busy() || !self.early.is_empty() {
            self.commit();
        }
        let serial = self.serial;
        // an MTL4 group without commit feedback may still read it past the event
        let Some(value) = self.n12_hold(serial, value) else {
            return;
        };
        // the batch's last buffer and the earlier ones still tracked (prologues, jobs):
        // the release waits for each, not for the event alone
        let mut buffers: Vec<vmmate_metal::Completion> =
            self.early.iter().map(|(c, _)| c.retained()).collect();
        if let Some(Ok(c)) = self.inflight.back().map(|(cb, _)| cb.completion()) {
            buffers.push(c);
        }
        self.reaper
            .release_after(self.event.retained(), serial, buffers, value);
    }

    /// The surfaces' uses still held (counted once per surface).
    #[doc(hidden)]
    pub fn surface_uses_held(&self) -> usize {
        let mut seen: Vec<*const vmmate_metal::SurfaceUse> =
            self.surface_uses.values().map(Arc::as_ptr).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }

    /// Commits the open command buffer if it holds more work than the budget allows (at an
    /// encoder boundary or after a dispatch: never mid-pass, which would have to settle the
    /// pass's deferred stores). True if it did.
    fn split_if_over(&mut self) -> bool {
        if !self.cb_budget.over() || !self.cb_used || self.cb.is_none() {
            return false;
        }
        self.cb_split = true;
        self.stats.cb_budget_splits += 1;
        self.commit();
        true
    }

    /// Ends the open encoder and commits the batch (if anything was encoded) without
    /// waiting; the batch signals the event with the next serial when it completes.
    fn commit(&mut self) {
        self.note_break(crate::tbdr::BreakCause::Commit);
        self.tbdr
            .pg_barrier(vmmate_gpucmd::passgraph::Barrier::Commit);
        let lane1 = self.lanes_before_commit();
        self.so_claim();
        if self.batch.prologue.is_some() || (self.batch_used && !self.cb_used) {
            // The batch's last buffer carries its signal.
            self.command_buffer_tracked();
        }
        // the occlusion sums of this buffer's queries (they make one if needed: a query that
        // drew nothing still gets its cell written)
        self.occlusion_flush(cmd_op::FENCE);
        self.er1.commit_ended |= self.linger;
        self.linger = false;
        self.er1_encoder_ended();
        if let Some(mut cb) = self.cb.take()
            && self.cb_used
        {
            self.serial += 1;
            if cbbudget::progress_on() {
                self.cb_budget
                    .committed(self.serial, std::mem::take(&mut self.cb_split));
            }
            if let Some(mut p) = self.batch.prologue.take() {
                self.lane0_link_in(&mut p, self.serial);
                p.commit();
                if let Ok(c) = p.completion() {
                    self.early.push_back((c, self.serial));
                }
            }
            self.lane0_link_in(&mut cb, self.serial);
            cb.finish_serial(&self.serials, self.serial);
            cb.commit();
            self.inflight.push_back((cb, self.serial));
            if let Some(w) = &self.warm {
                w.note_commit(self.serial);
            }
        }
        self.cb_used = false;
        self.batch_used = false;
        self.cb_encoders = 0;
        self.tbdr.clear_enc_live();
        self.batch.reset();
        self.er2_committed();
        self.lanes_after_commit(lane1);
    }

    /// A marked batch claims the host-wide GS/stream-output token before its buffers are
    /// committed (`VMMATE_GPU_SO_SERIAL=1`, `soserial`): bounded, never holding anything
    /// across the wait. Clears the mark; off, one switch read per marked batch.
    fn so_claim(&mut self) {
        if !std::mem::take(&mut self.so_marked) || !soserial::on() {
            return;
        }
        if self.so_serial.is_none() {
            self.so_serial = soserial::SoSerial::open().map(Box::new);
            if let (Some(s), Some(f)) = (&self.so_serial, &self.fences) {
                f.set_so_release(s.releaser().clone());
            }
        }
        let serial = self.encoding_serial();
        // out while it claims: a waiting claim retires this executor to free its own token
        let Some(mut s) = self.so_serial.take() else {
            return;
        };
        let c = s.claim(serial, &mut || {
            self.retire();
            self.completed
        });
        self.so_serial = Some(s);
        soserial::SoSerial::count(c, &mut self.stats);
    }

    /// Waits (bounded) until serial `s` completed: commits first if `s` is being encoded,
    /// then retires. A serial never committed (nothing encoded) counts as done.
    fn wait_serial(&mut self, op: u16, s: u64) -> Result<(), ExecError> {
        if s > self.serial {
            self.commit();
        }
        let s = s.min(self.serial);
        self.retire();
        if self.completed >= s {
            return Ok(());
        }
        let timed_out = || ExecError::Metal {
            op,
            msg: "GPU work did not complete in time".into(),
        };
        let wait = self.gpu_wait();
        let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
        let signalled = self.event.wait(s, wait);
        if let Some(t0) = t0 {
            let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
            vmmate_bstats::unix::add(vmmate_bstats::col::FW_EXEC_NS, ns);
        }
        // the event, then any earlier prologue buffer (the event may run ahead of those)
        if !signalled {
            self.note_hang();
            return Err(timed_out());
        }
        let mut early_err: Option<String> = None;
        for (p, ps) in &self.early {
            if *ps <= s {
                match p.wait_for(wait) {
                    Some(Ok(())) => {}
                    Some(Err(msg)) => {
                        early_err = Some(msg);
                        break;
                    }
                    None => {
                        self.note_hang();
                        return Err(timed_out());
                    }
                }
            }
        }
        if let Some(msg) = early_err {
            if self.tbdr.clear_elide.enabled() {
                self.tbdr.clear_elide.bump_epoch();
            }
            return Err(ExecError::Metal { op, msg });
        }
        self.retire();
        Ok(())
    }

    /// How long a bounded GPU wait blocks: [`fences::GPU_WAIT`], or a single poll while the
    /// GPU is known hung (`gpu_hung`).
    fn gpu_wait(&self) -> std::time::Duration {
        if self.gpu_hung() {
            std::time::Duration::ZERO
        } else {
            fences::GPU_WAIT
        }
    }

    /// A bounded GPU wait timed out: the first miss is only suspected (a legitimate job may
    /// run past [`fences::GPU_WAIT`]); a second one with nothing completed since latches
    /// the hang (counted once until the GPU recovers).
    fn note_hang(&mut self) {
        if self.tbdr.clear_elide.enabled() {
            self.tbdr.clear_elide.bump_epoch();
        }
        let (next, latched) = hang_miss(self.gpu_hung, self.completed);
        self.gpu_hung = Some(next);
        self.hang_changed();
        self.stats.gpu_hangs += u64::from(latched);
        // the producer is told of a hang and in-place reads stop
        if self.zc {
            self.zc = false;
            self.stats.zc_hang_disables += 1;
            self.stats.zc_disabled_at = self.stats.commands.max(1);
        }
    }

    /// Whether the GPU is known hung (two bounded waits timed out and nothing completed
    /// since).
    pub fn gpu_hung(&self) -> bool {
        self.gpu_lost || self.fence_lost() || self.gpu_hung.is_some_and(|(_, n)| n >= HANG_MISSES)
    }

    /// Ends the open encoder, commits the batch and waits for all GPU work. Counted in the
    /// boundary columns `exec_sync` (by `cause`), `exec_sync_ns`, `exec_sync_late_ns` and
    /// `fw_exec_ns` (docs/designs/stall-counters.md).
    fn sync(&mut self, op: u16, cause: SyncCause) -> Result<(), ExecError> {
        let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
        let mut late_ns = 0;
        let r = self.sync_wait(op, t0.is_some().then_some(&mut late_ns));
        if let Some(t0) = t0 {
            use vmmate_bstats::{col, unix::add};
            let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
            add(col::EXEC_SYNC, 1);
            add(col::EXEC_SYNC_NS, ns);
            add(col::EXEC_SYNC_LATE_NS, late_ns);
            add(col::FW_EXEC_NS, ns);
            for &c in cause.columns() {
                add(c, 1);
            }
        }
        r
    }

    /// [`Self::sync`]'s wait. `late_ns` (counting on): set to how long after the GPU finished
    /// the last command buffer (its GPUEndTime) the wait returned. With
    /// `VMMATE_EXEC_SYNC_EVENT=1` ([`sync_event_on`], audit F2) the last buffer is waited for
    /// on the executor's shared event (a kernel wait the GPU's signal ends) instead of by
    /// polling its status with naps of up to 1 ms.
    fn sync_wait(&mut self, op: u16, late_ns: Option<&mut u64>) -> Result<(), ExecError> {
        self.commit();
        let mut done: Vec<_> = self.inflight.drain(..).collect();
        let last = done.pop();
        // `completed` moves only once the waits below succeeded: after a timeout a hung
        // buffer may still read what `retire` / `Heaps::collect` would free (review)
        let target = self.serial;
        // Bounded: a buffer that never completes (a GPU hang, a job a
        // worker never committed) is an error, not a thread blocked forever.
        let timed_out = |status: String| ExecError::Metal {
            op,
            msg: format!("GPU work did not complete in time ({status})"),
        };
        let wait = self.gpu_wait();
        // a known hung GPU gets no extra time
        let slack = if wait.is_zero() { wait } else { SYNC_SLACK };
        let start = std::time::Instant::now();
        // taken first, as the polling arm does: a timeout below leaves none queued for the next
        // sync to wait on again
        let early = std::mem::take(&mut self.early);
        // F2: the last buffer first, on the event; the earlier prologues are done by then
        let signalled = match &last {
            Some((cb, serial)) if sync_event_on() => {
                let r = cb.wait_signal(&self.event, *serial, wait);
                if r.is_none() {
                    self.note_hang();
                    return Err(timed_out(cb.status_text()));
                }
                r
            }
            _ => None,
        };
        let woke = signalled
            .is_some()
            .then(vmmate_metal::displaylink::host_now_seconds);
        for (p, _) in early {
            let Some(r) = p.wait_for(wait) else {
                self.note_hang();
                return Err(timed_out(p.status_text()));
            };
            r.map_err(|msg| ExecError::Metal { op, msg })?;
            self.stats.gpu_us += (p.gpu_seconds() * 1e6) as u64;
            self.early_ran(&p);
        }
        if let Some((cb, serial)) = last {
            let Some(r) = signalled.or_else(|| cb.wait_for(wait)) else {
                self.note_hang();
                return Err(timed_out(cb.status_text()));
            };
            if let Some(late) = late_ns {
                let woke = woke.unwrap_or_else(vmmate_metal::displaylink::host_now_seconds);
                *late = sync_late_ns(woke, cb.gpu_end_time());
            }
            // this buffer can end while work before it still runs: only the event covers both
            let left = d12n::glue::n12_sync_budget(wait, start.elapsed()).max(slack);
            if !self.event.wait(serial, left) {
                self.note_hang();
                return Err(timed_out(format!("work before batch {serial}")));
            }
            if let Err(msg) = &r
                && (cbbudget::progress_on() || cbbudget::remove_latch_on())
            {
                self.note_cb_failed(serial, msg);
            }
            r.map_err(|msg| ExecError::Metal { op, msg })?;
            // the event is there: the earlier ones are done too
            let budget = cbbudget::progress_on() || cbbudget::remove_latch_on();
            done.push((cb, serial));
            for (cb, serial) in &done {
                let s = cb.gpu_seconds();
                self.stats.gpu_us += (s * 1e6) as u64;
                // an earlier buffer may have been killed or dropped while the last one ran
                match cb.poll() {
                    Some(Err(msg)) => {
                        if budget {
                            self.note_cb_failed(*serial, &msg);
                        }
                        self.report(ExecError::Metal { op, msg });
                    }
                    _ if budget => self.cb_budget.finished(*serial, s),
                    _ => {}
                }
            }
            self.completed = self.completed.max(self.event.signaled_value());
        }
        // an MTL4 group committed after the last classic buffer is not in `inflight` (it has no
        // Metal completion): its gate signal says it finished (one sync stays within `wait`)
        let rem = d12n::glue::n12_sync_budget(wait, start.elapsed());
        if let Err(err) = self.n12_wait_last_group(rem) {
            return match err {
                d12n::glue::GroupWaitErr::TimedOut(g) => {
                    self.note_hang();
                    Err(timed_out(format!("MTL4 group {g}")))
                }
                d12n::glue::GroupWaitErr::Failed(msg) => Err(ExecError::Metal { op, msg }),
            };
        }
        // a group's gate comes just before its serial
        if !self.event.wait(target, rem.max(slack)) {
            self.note_hang();
            return Err(timed_out(format!("batch {target}")));
        }
        self.completed = target;
        self.gpu_hung = None;
        self.hang_changed();
        if let Some(s) = &self.so_serial {
            s.releaser().release(target);
        }
        Ok(())
    }

    /// The hang state changed: the zero texture's wait follows [`Self::gpu_wait`], and once the
    /// GPU is not known hung a zero texture may be tried again.
    fn hang_changed(&mut self) {
        let wait = self.gpu_wait();
        let zeros = &mut self.bind.zero_textures;
        zeros.wait = wait;
        if !wait.is_zero() {
            zeros.timed_out = false;
        }
    }

    /// A Fence: signalled now if no GPU work is outstanding, else once the GPU reaches
    /// it (the batch is committed so the GPU starts on it; nothing waits).
    fn fence(&mut self, value: u64) -> Option<u64> {
        self.commit();
        self.retire();
        let slab_early = self.cb_slab_read_serial > self.completed && !self.early.is_empty();
        if self.pending.is_empty() && self.completed >= self.serial && !slab_early {
            ftrace::ev(ftrace::Ev::Immediate, value);
            return Some(value);
        }
        ftrace::ev(ftrace::Ev::Commit, value);
        self.pending.push_back((self.serial, value));
        // Zero-copy uploads: the fence frees upload-heap ranges that earlier command buffers
        // of the batch (prologues, buffers committed before a job) may still blit from, and
        // the event may run ahead of those: the watch waits for them too.
        // A held GS/stream-output token (`soserial`) is released by the fence thread after this
        // batch: its job and prologue buffers hold marked work too, so they are watched as well.
        // Once lanes are linked (the first lane record), lane-1 command buffers are watched too: a
        // D3D12 fence covers its compute queue's work.
        let so_held = (self.so_serial.as_ref()).is_some_and(|s| s.pending(self.completed));
        let linked = self.lanes_linked();
        if linked {
            self.stats.lane_tracked += 1;
        }
        let before: Vec<vmmate_metal::Completion> =
            if self.heap_read_serial > self.completed || slab_early || so_held || linked {
                (self.early.iter())
                    .filter(|(_, s)| *s <= self.serial)
                    .map(|(c, _)| c.retained())
                    .collect()
            } else {
                Vec::new()
            };
        let event_only = d12n::glue::fence_event_only(self.n12_last_group(), self.serial);
        if let Some(f) = self.fences.as_mut() {
            // The last committed buffer carries `serial` (it is in flight, or `completed`
            // would have reached it); the queue completes in order. An MTL4 group (native
            // lists) has no completion: the event alone.
            let serial = self.serial;
            match self.inflight.back().map(|(cb, _)| cb.completion()) {
                Some(Ok(c)) if !event_only => {
                    f.watch_after(before, c, value, Some((self.event.retained(), serial)))
                }
                // A sync that timed out drained `inflight` while its work may still run: without
                // a buffer the event decides.
                _ => f.watch_event(before, value, self.event.retained(), serial),
            }
        }
        None
    }

    /// Whether GPU work may still read resources (a CPU write would race it): the
    /// executor's batches or a window layer copy (it reads the back buffer).
    fn gpu_busy(&self) -> bool {
        self.cb_used
            || self.batch_used
            || self.event.signaled_value() < self.serial
            || self.copies.busy()
            || self.lanes.as_ref().is_some_and(|l| l.busy())
    }

    /// Invalidates the parent texture behind `id` (texture, view, or texture UAV) in
    /// `clear_elide`.
    pub(crate) fn clearelide_invalidate_obj(&mut self, id: u32) {
        if let Some(pid) = self.parent_of(id).map(tbdr::spec_id) {
            self.tbdr.clear_elide.invalidate_parent(pid);
        }
    }

    /// Invalidates every attachment parent of `pass` in `clear_elide`.
    pub(crate) fn clearelide_invalidate_pass(&mut self, pass: &Pass) {
        if !self.tbdr.clear_elide.enabled() {
            return;
        }
        for p in pass.parents[..pass.count]
            .iter()
            .chain(std::iter::once(&pass.depth_parent))
            .flatten()
        {
            self.tbdr.clear_elide.invalidate_parent(tbdr::spec_id(p));
        }
    }

    fn clearelide_invalidate_draw(&mut self) {
        // Any graphics descriptor heap (VS=0, PS=1, GS=2, HS=4, DS=5) may bind a texture UAV.
        if [0usize, 1, 2, 4, 5]
            .iter()
            .any(|&i| self.heaps.stages[i].res != 0)
        {
            self.tbdr.clear_elide.invalidate_all();
            return;
        }
        if let Some(p) = &self.pass {
            for parent in p.parents[..p.count]
                .iter()
                .chain(std::iter::once(&p.depth_parent))
                .flatten()
            {
                self.tbdr
                    .clear_elide
                    .invalidate_parent(tbdr::spec_id(parent));
            }
        }
        for u in self.bind.uavs.iter().flatten() {
            if u.words.is_none()
                && let Some(t) = u
                    .parent
                    .as_ref()
                    .or(u.texture.as_ref())
                    .filter(|t| t.buffer_source().is_none())
            {
                self.tbdr.clear_elide.invalidate_parent(tbdr::spec_id(t));
            }
        }
    }

    fn clearelide_invalidate_dispatch(&mut self) {
        // Compute descriptor heap (CS=3) may bind a texture UAV.
        if self.heaps.stages[3].res != 0 {
            self.tbdr.clear_elide.invalidate_all();
            return;
        }
        for u in self.compute.uavs.iter().flatten() {
            if u.words.is_none()
                && let Some(t) = u
                    .parent
                    .as_ref()
                    .or(u.texture.as_ref())
                    .filter(|t| t.buffer_source().is_none())
            {
                self.tbdr.clear_elide.invalidate_parent(tbdr::spec_id(t));
            }
        }
    }

    fn clearelide_post_core(&mut self, cmd: &vmmate_gpucmd::Cmd<'_>) {
        use vmmate_gpucmd::clearelide::{Action, core_action};
        if !self.tbdr.clear_elide.enabled() {
            return;
        }
        match core_action(cmd, |id| {
            matches!(self.objects.get(&id), Some(Object::Buffer(_)))
        }) {
            Action::Preserve | Action::RenderPass | Action::ClearView | Action::Destroy(_) => {}
            Action::InvalidateObject(id) => self.clearelide_invalidate_obj(id),
            Action::Draw => self.clearelide_invalidate_draw(),
            Action::Dispatch => self.clearelide_invalidate_dispatch(),
            Action::BindUavs | Action::MarkIneligible(_) | Action::MarkIneligiblePair(_, _) => {}
            Action::InvalidateAll => self.tbdr.clear_elide.invalidate_all(),
        }
    }

    fn clearelide_post_ext(&mut self, cmd: &Ext<'_>) {
        use vmmate_gpucmd::clearelide::{Action, ext_action};
        if !self.tbdr.clear_elide.enabled() {
            return;
        }
        if matches!(cmd, Ext::Discard { .. }) {
            self.tbdr.clear_elide.bump_epoch();
            return;
        }
        match ext_action(cmd) {
            Action::Preserve | Action::RenderPass | Action::ClearView | Action::Destroy(_) => {}
            Action::InvalidateObject(id) => self.clearelide_invalidate_obj(id),
            Action::Draw => self.clearelide_invalidate_draw(),
            Action::Dispatch => self.clearelide_invalidate_dispatch(),
            Action::BindUavs => {
                if let Ext::SetUnorderedAccessViews { stage, views, .. } = cmd {
                    if !matches!(
                        stage,
                        vmmate_gpucmd::cmd::ShaderStage::Pixel
                            | vmmate_gpucmd::cmd::ShaderStage::Compute
                    ) {
                        self.tbdr.clear_elide.invalidate_all();
                    } else {
                        for v in views.iter() {
                            if v != 0 {
                                self.clearelide_invalidate_obj(v);
                            }
                        }
                    }
                }
            }
            // ShareTexture/OpenSharedTexture/ImportSurface pin inside exec_ext (where newly
            // created objects exist); pre-emptively invalidate existing texture id if present.
            Action::MarkIneligible(id) => self.clearelide_invalidate_obj(id),
            Action::MarkIneligiblePair(_, _) => {}
            Action::InvalidateAll => self.tbdr.clear_elide.invalidate_all(),
        }
    }

    /// Records the cause ending the currently open render encoder (no-op when stats are off
    /// or no render encoder is open).
    #[inline]
    pub(crate) fn note_break(&mut self, cause: crate::tbdr::BreakCause) {
        if self.tbdr.report_on() && self.encoder_open() {
            self.tbdr.note_break(cause, self.pass.is_some());
        }
    }

    /// [`Self::note_break`] for an out-of-pass clear-only encoder flushed by `class`.
    #[inline]
    pub(crate) fn note_clear_break(&mut self, class: crate::tbdr::FlushClass) {
        if self.tbdr.report_on() && self.encoder_open() {
            self.tbdr.note_clear_break(class, self.pass.is_some());
        }
    }

    /// Ends the open render encoder (the pass, if any, reopens with Load at its next
    /// draw).
    fn end_encoder(&mut self) {
        self.note_break(crate::tbdr::BreakCause::Other);
        self.linger = false;
        self.er1_encoder_ended();
        if let Some(cb) = &mut self.cb {
            cb.end_encoding();
        }
        self.tbdr.clear_enc_live();
    }

    fn encoder_open(&self) -> bool {
        self.cb.as_ref().is_some_and(|cb| cb.in_render_pass())
    }

    /// Opens a render encoder on the batch's command buffer (ending the open one).
    fn open(
        &mut self,
        pass: &RenderPass<'_>,
        deferred: bool,
    ) -> Result<(), vmmate_metal::RenderPassError> {
        self.note_break(crate::tbdr::BreakCause::Other);
        // tessellation hoisting (design 12.26, rule 2): only while the pass's encoders open
        // on an empty buffer (an upload blit before the first draw, or an earlier encoder of
        // the pass, would run after a hoisted pre-pass otherwise). Applied only after
        // `try_render_pass*` succeeds so a failed attempt does not taint a RetryTrimmed retry.
        let was_used = self.cb_used;
        let had_cb = self.cb.is_some();
        self.linger = false;
        self.er1_encoder_ended();
        let resolves = std::mem::take(&mut self.tbdr.pending_resolves);
        self.occlusion_encoder_end(cmd_op::BEGIN_PASS);
        let vis = self.occlusion_pass();
        let cb = self.command_buffer_tracked();
        cb.set_visibility_buffer(vis.as_ref());
        let open_res = if deferred {
            let r: Vec<(usize, &Texture, u32, u32)> = resolves
                .iter()
                .map(|r| (r.slot, &*r.target, r.level, r.slice))
                .collect();
            cb.try_render_pass_deferred_resolving(pass, &r).map(|e| {
                // scratch resolves are on from the start (a later pass reads the scratch only
                // through the copy at the ResolveSubresource); a hinted resolve into the app's
                // texture only when that ResolveSubresource ends the encoder (`hinted_resolve`):
                // an encoder ending any other way must not write the app's texture early
                for r in resolves.iter().filter(|r| !r.direct) {
                    e.set_resolve(r.slot, true);
                }
            })
        } else {
            cb.try_render_pass(pass).map(|_| ())
        };
        match open_res {
            Ok(()) => {
                if was_used {
                    self.tess_hoist.clean = false;
                }
                self.stats.render_encoders += 1;
                self.bind.encoder_changed();
                Ok(())
            }
            Err(err) => {
                if vis.is_some() {
                    self.stats.occl_passes = self.stats.occl_passes.saturating_sub(1);
                }
                if !had_cb && !was_used {
                    self.cb_used = false;
                }
                Err(err)
            }
        }
    }

    /// The batch's command buffer (created on first use), about to be encoded into by
    /// work whose resources `passes` does not track (nothing is hoisted past it).
    fn command_buffer(&mut self) -> &mut CommandBuffer {
        self.batch.opaque = true;
        self.command_buffer_tracked()
    }

    /// [`Executor::command_buffer`] for work that records what it references in
    /// `batch` (or references no texture).
    fn command_buffer_tracked(&mut self) -> &mut CommandBuffer {
        self.linger = false;
        self.main_buffer()
    }

    /// The executor's own command buffer.
    fn main_buffer(&mut self) -> &mut CommandBuffer {
        self.cb_used = true;
        self.batch_used = true;
        if self.cb.is_none() {
            self.stats.command_buffers += 1;
        }
        if self.cb.is_none() {
            let mut cb = self.queue.command_buffer();
            self.copies
                .wait_in(&mut cb, usize::from(self.lane1_active()));
            self.lane_waits_in(&mut cb);
            if let Some(p) = &self.batch.prologue {
                p.precedes(&cb);
            }
            self.cb = Some(cb);
        }
        self.cb.as_mut().expect("just made")
    }

    /// Under persistent pass bindings, records every bound graphics SRV/UAV parent texture in
    /// the current batch so upload hoisting (`passes`) never moves a later upload ahead of a
    /// pass that reads a persisted binding without re-sending `SetShaderResources`.
    fn touch_persisted_bindings(&mut self) {
        if !self.persist_pass || !self.passopt.hoist {
            return;
        }
        for stage in 0..bind::STAGES {
            for slot in bind::bits128(self.bind.srv_bound[stage]) {
                if let Some(parent) = &self.bind.srv_parents[stage][slot] {
                    self.batch.touch(parent);
                }
            }
        }
        for parent in self.tbdr.ps_uavs.iter().flatten() {
            self.batch.touch(parent);
        }
    }

    /// (Re)opens the current pass's encoder; reopening loads instead of clearing again.
    fn open_pass(&mut self) {
        let _ = self.open_pass_cover();
    }

    /// [`Self::open_pass`], returning `Some((cover_mask, (slots, bytes, is_static)))` when
    /// this call opened a fresh encoder with G-COVER `Load::DontCare` applied on `cover_mask`
    /// so `Executor::draw` can commit stats after `e.draw` or roll back on post-open abort
    /// (880 M1).
    fn open_pass_cover(&mut self) -> Option<(u8, (u32, u64, bool))> {
        let size = empty_pass_size(self.bind.viewport.as_ref());
        let pass = self.pass.as_mut()?;
        if pass.failed {
            return None;
        }
        // An attachment-less pass is as large as the viewport it draws with: Apple GPUs
        // walk every tile of the render area, and the 16384x16384 maximum cost Godot's
        // light-cluster raster ~3 ms a frame (d3d12-p5). A later draw with a viewport
        // outside it reopens the pass (`empty_pass_outgrown`).
        if pass.attachment_less() {
            (pass.width, pass.height) = size;
            self.stats.empty_pass_kpixels += u64::from(size.0) * u64::from(size.1) / 1024;
        }
        let was_unopened = !pass.opened;
        let mut cover_mask = std::mem::take(&mut pass.cover_applied_mask);
        let mut cover_pending = pass.cover_pending.take();
        if self.tbdr.cover_mode() != CoverMode::Log || !was_unopened {
            pass.cover_load_mask = 0;
            pass.first_draw_checked = true;
        }
        if pass.opened {
            let s = &mut self.stats;
            match &self.cb {
                None => s.reopen_commit += 1,
                Some(cb) if cb.in_blit() => s.reopen_blit += 1,
                Some(cb) if cb.in_compute() => s.reopen_compute += 1,
                Some(_) => s.reopen_other += 1,
            }
            self.tbdr.note_reopen();
        }
        pass.opened = true;
        // A command buffer of very many render passes (an app drawing many small passes
        // with no Present between them, a backlog drained at once: Direct2D effects) grows
        // its kernel command buffer by copying it, ever larger (memmove was ~35 % of the
        // executor thread): it is committed every so many encoders.
        self.cb_encoders += 1;
        if (self.cb_encoders > MAX_ENCODERS_PER_BUFFER || self.occlusion_wants_commit())
            && self.cb.is_some()
        {
            self.commit();
            self.cb_encoders = 1;
        } else if self.cb_budget.over() && self.split_if_over() {
            self.cb_encoders = 1;
        }
        for _attempt in 0..=COLOR_SLOTS {
            let pass = self.pass.as_mut()?;
            if pass.failed {
                return None;
            }
            let textures = pass.targets.clone();
            let (layers, depth_layers) = (pass.layers, pass.depth_layers);
            let depth = pass.depth.clone();
            let loads = std::mem::replace(&mut pass.loads, [Load::Load; COLOR_SLOTS]);
            let depth_load = std::mem::replace(&mut pass.depth_load, Load::Load);
            let stencil_load = std::mem::replace(&mut pass.stencil_load, Load::Load);
            let count = pass.count;
            let formats = pass.formats;
            let samples = pass.samples;
            let orig_sig = pass.orig_sig;
            let size = (pass.width, pass.height);
            let (parents, depth_parent) = (pass.parents.clone(), pass.depth_parent.clone());
            if self.tbdr.clear_elide.enabled() {
                for p in parents[..count]
                    .iter()
                    .chain(std::iter::once(&depth_parent))
                    .flatten()
                {
                    self.tbdr.clear_elide.invalidate_parent(tbdr::spec_id(p));
                }
            }
            let deferred = self.tbdr.on() && !self.dumping();
            if deferred {
                self.plan_resolves(
                    &textures[..count],
                    &parents[..count],
                    &layers[..count],
                    depth_parent.as_ref(),
                );
            }
            {
                let colors: Vec<_> = (0..count)
                    .filter_map(|i| match (&textures[i], &parents[i]) {
                        (Some(t), Some(p)) => Some((i, t, p, layers[i], loads[i])),
                        _ => None,
                    })
                    .collect();
                let d = match (&depth, &depth_parent) {
                    (Some(t), Some(p)) => Some((t, p, depth_layers, depth_load, stencil_load)),
                    _ => None,
                };
                self.tbdr.opened(size, &colors, d, deferred);
            }
            // memoryless stand-ins of transient attachments (`tbdr`, VMMATE_TBDR_SPEC=1)
            let (standins, depth_standin) = self.spec_attach(size);
            // KEEP and BLIND rely on DontCare stores writing nothing back: only once the self-test
            // proved that on this device
            let proven = deferred && (self.tbdr.keep || self.tbdr.blind_pass != 0) && {
                selftest::keep_start(&self.device);
                selftest::keep_ready()
            };
            // BLIND (`tbdr`): aspects loaded with Load that no draw of the pass is predicted to
            // touch load DontCare (and store DontCare, `Tbdr::apply_open`); never next to a
            // memoryless stand-in (a split could not keep what it drew)
            let blind = match &depth {
                Some(t)
                    if proven
                        && self.tbdr.blind_pass != 0
                        && t.samples() <= 1
                        && !t.is_sparse()
                        && depth_standin.is_none()
                        && standins.iter().all(Option::is_none) =>
                {
                    let mut b = 0;
                    if matches!(depth_load, Load::Load) {
                        b |= vmmate_gpucmd::dsblind::DEPTH;
                    }
                    if matches!(stencil_load, Load::Load) && t.format().has_stencil() {
                        b |= vmmate_gpucmd::dsblind::STENCIL;
                    }
                    b & self.tbdr.blind_pass
                }
                _ => 0,
            };
            let depth_load_eff = if blind & vmmate_gpucmd::dsblind::DEPTH != 0 {
                Load::DontCare
            } else {
                depth_load
            };
            let stencil_load_eff = if blind & vmmate_gpucmd::dsblind::STENCIL != 0 {
                Load::DontCare
            } else {
                stencil_load
            };
            // Slots without a target are holes (None).
            let targets: [Option<ColorTarget<'_>>; COLOR_SLOTS] = std::array::from_fn(|i| {
                textures[i].as_ref().map(|texture| ColorTarget {
                    texture: standins[i].as_ref().unwrap_or(texture),
                    load: loads[i],
                    layers: layers[i],
                })
            });
            let open_res = self.open(
                &RenderPass {
                    colors: &targets[..count],
                    depth: depth.as_ref().map(|texture| DepthTarget {
                        texture: depth_standin.as_ref().unwrap_or(texture),
                        depth: depth_load_eff,
                        stencil: stencil_load_eff,
                        layers: depth_layers,
                    }),
                    empty_size: Some(size),
                },
                deferred,
            );
            match open_res {
                Ok(()) => {
                    let opened_cover = cover_pending
                        .take()
                        .filter(|_| cover_mask != 0)
                        .map(|pending| (cover_mask, pending));
                    if was_unopened {
                        self.tbdr.flush_pg_srvs();
                    }
                    if self.tbdr.report_on() {
                        let cost = self.tile_limits.pass_color_cost(&formats[..count], samples);
                        self.tbdr.note_tile_cost(cost);
                    }
                    self.mrt_degrade.on_metal_success(orig_sig, count);
                    self.touch_persisted_bindings();
                    self.tbdr.note_encoder_opened();
                    self.spec_apply();
                    if deferred {
                        let keep = self.tbdr.keep && proven;
                        if let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) {
                            self.tbdr.apply_open(e, blind, keep);
                        }
                    }
                    return opened_cover;
                }
                Err(err) => {
                    if cover_pending.take().is_some() {
                        self.tbdr.record_cover_rejected(CoverReject::Other);
                    }
                    self.abort_failed_pass_tbdr(&parents[..count], depth_parent.as_ref());
                    match self.mrt_degrade.on_metal_failure(
                        orig_sig,
                        &formats[..count],
                        samples,
                        self.tile_limits,
                    ) {
                        vmmate_metal::FailureAction::Skip { log } => {
                            self.cb_encoders = self.cb_encoders.saturating_sub(1);
                            self.tbdr.note_tile_rejected();
                            if self.tbdr.cover_on() {
                                self.tbdr.clear_pg_srvs();
                            }
                            // Flush any Load::Clear (including folded standalone clears) via
                            // single-attachment clear passes so preceding clears never vanish.
                            for i in 0..count {
                                if let (Load::Clear(rgba), Some(view), Some(parent)) =
                                    (loads[i], &textures[i], &parents[i])
                                {
                                    let hc = passes::HeldClear {
                                        view: view.clone(),
                                        parent: parent.clone(),
                                        layers: layers[i],
                                        what: passes::ClearValue::Color(rgba),
                                        elide: None,
                                    };
                                    self.encode_clear(&hc);
                                }
                            }
                            if let (Some(view), Some(parent)) = (&depth, &depth_parent) {
                                let d = match depth_load {
                                    Load::Clear(v) => Some(v),
                                    _ => None,
                                };
                                let st = match stencil_load {
                                    Load::Clear(v) => Some(v),
                                    _ => None,
                                };
                                if d.is_some() || st.is_some() {
                                    let hc = passes::HeldClear {
                                        view: view.clone(),
                                        parent: parent.clone(),
                                        layers: depth_layers,
                                        what: passes::ClearValue::DepthStencil(d, st),
                                        elide: None,
                                    };
                                    self.encode_clear(&hc);
                                }
                            }
                            if let Some(p) = self.pass.as_mut() {
                                p.failed = true;
                            }
                            if log {
                                eprintln!(
                                    "vmmate-gpu: render pass failed ({err}); skipping draws \
                                     (set VMMATE_GPU_MRT_DEGRADE=1 to trim trailing MRTs on failure)"
                                );
                            }
                            self.report(ExecError::Metal {
                                op: cmd_op::BEGIN_PASS,
                                msg: err.to_string(),
                            });
                            return None;
                        }
                        vmmate_metal::FailureAction::RetryTrimmed { keep_len, log } => {
                            self.tbdr.note_tile_degraded();
                            if log {
                                eprintln!(
                                    "vmmate-gpu: VMMATE_GPU_MRT_DEGRADE trimming failed pass \
                                     ({err}) from {count} to {keep_len} colour slots"
                                );
                            }
                            // Flush any Load::Clear on dropped slots via single-RT clear passes.
                            for i in keep_len..count {
                                if let (Load::Clear(rgba), Some(view), Some(parent)) =
                                    (loads[i], &textures[i], &parents[i])
                                {
                                    let hc = passes::HeldClear {
                                        view: view.clone(),
                                        parent: parent.clone(),
                                        layers: layers[i],
                                        what: passes::ClearValue::Color(rgba),
                                        elide: None,
                                    };
                                    self.encode_clear(&hc);
                                }
                            }
                            if let Some(p) = self.pass.as_mut() {
                                for i in keep_len..count {
                                    p.targets[i] = None;
                                    p.formats[i] = None;
                                    p.parents[i] = None;
                                    p.loads[i] = Load::DontCare;
                                }
                                // Restore kept slots' and depth/stencil load actions for the retry,
                                // restoring any G-COVER-upgraded Load::DontCare back to Load::Load
                                // so a retried pass never receives a cover-proved DontCare.
                                p.loads =
                                    cover::restore_retry_loads(&loads, cover_mask, keep_len, count);
                                cover_mask = 0;
                                p.depth_load = depth_load;
                                p.stencil_load = stencil_load;
                                p.count = keep_len;
                                let keep_mask = if keep_len >= COLOR_SLOTS {
                                    u8::MAX
                                } else {
                                    (1u8 << keep_len) - 1
                                };
                                p.cover_load_mask &= keep_mask;
                            }
                            self.bind.pipe_dirty = true;
                        }
                    }
                }
            }
        }
        None
    }

    /// Ends the open render encoder in the middle of its pass (the pass reopens with Load at
    /// its next draw): TB2's predicted stores of it become stores first (`tbdr`).
    fn end_encoder_mid_pass(&mut self) {
        let enc = self.cb.as_mut().and_then(|cb| cb.render_encoder());
        self.tbdr.mid_pass_end(enc);
        self.end_encoder();
    }

    /// BLIND (`tbdr`) before a draw: what the draw's depth/stencil state touches is learned,
    /// and an open encoder with a blind aspect the draw touches ends first (blind aspects
    /// store nothing, so the texture still holds what the pass loads again).
    fn blind_check(&mut self) {
        if self.tbdr.blind.mode == vmmate_gpucmd::dsblind::Mode::Off {
            return;
        }
        let Some(depth_parent) = self.pass.as_ref().and_then(|p| p.depth_parent.as_ref()) else {
            return;
        };
        let parent = tbdr::spec_id(depth_parent);
        let Some(state) = self.bind.state.as_ref() else {
            return;
        };
        let (d, s) = state.depth_stencil.desc().touches();
        let d = d || self.bind.depth_bounds_on();
        let aspects = (u8::from(d) * vmmate_gpucmd::dsblind::DEPTH)
            | (u8::from(s) * vmmate_gpucmd::dsblind::STENCIL);
        if aspects == 0 {
            return;
        }
        self.tbdr.blind_pass &= !aspects;
        let blind = if self.encoder_open() {
            self.tbdr.open_blind()
        } else {
            0
        };
        if self.tbdr.blind.touch(aspects, blind) != 0 {
            self.tbdr.blind.split(parent);
            self.tbdr.note_blind_split();
            self.note_break(crate::tbdr::BreakCause::BlindSplit);
            self.end_encoder_mid_pass();
        }
    }
}

/// The render area of an attachment-less pass drawn with `vp`: the viewport's far corner,
/// rounded up to 32-pixel tiles; the largest when no viewport is set.
pub(crate) fn empty_pass_size(vp: Option<&vmmate_gpucmd::cmd::Viewport>) -> (u32, u32) {
    let Some(v) = vp else {
        return (MAX_TEXTURE_DIM, MAX_TEXTURE_DIM);
    };
    let edge = |o: f32, len: f32| {
        let e = (o.max(0.0) + len.max(0.0)).ceil();
        if !e.is_finite() || e >= MAX_TEXTURE_DIM as f32 {
            return MAX_TEXTURE_DIM;
        }
        (e as u32).max(1).next_multiple_of(32).min(MAX_TEXTURE_DIM)
    };
    (edge(v.x, v.width), edge(v.y, v.height))
}

impl Executor {
    /// The open attachment-less pass's encoder is smaller than the bound viewport.
    pub(crate) fn empty_pass_outgrown(&self) -> bool {
        self.pass.as_ref().is_some_and(|p| {
            p.attachment_less() && {
                let (w, h) = empty_pass_size(self.bind.viewport.as_ref());
                w > p.width || h > p.height
            }
        })
    }
}

impl Drop for Executor {
    /// The imported surfaces' uses are given back after the GPU work committed so far
    /// (bounded: `reap`), not under it.
    fn drop(&mut self) {
        if self.startup.end_at_drop() {
            self.print_startup(startup::Why::Drop);
        } else if self.startup.shaders() {
            // (its start-up phase ended earlier: the totals at the end)
            self.print_lookahead(startup::Why::Drop);
        }
        if let Some(l) = shader::DXBC_NEXT_ROUTE.detach(shader::dxbc_next()) {
            vmmate_gpucmd::diag::line("vmmate-gpu: ", format_args!("{l}"));
        }
        // native-list groups read what Reg12 keeps alive (bounded, like the fence shutdown)
        // (on a hung GPU, or past the wait, the native side is leaked with the releases it holds:
        // the GPU may still read its jobs, what Reg12 keeps and the held tile pools)
        if let Some(s) = self.n12_last_group().filter(|&s| s > self.completed)
            && (self.gpu_hung() || !self.event.wait(s, fences::SHUTDOWN_WAIT))
        {
            self.n12_log(true);
            std::mem::forget(self.n12.take());
        }
        // releases held for MTL4 groups go to the reaper (bounded by its shutdown wait)
        self.n12_unhold();
        self.n12_log(true);
        if !self.surface_uses.is_empty() {
            let uses = std::mem::take(&mut self.surface_uses);
            if std::thread::panicking() || self.stopped.is_some() {
                // nothing more is encoded on a broken executor: after what was committed
                let buffers = self
                    .inflight
                    .back()
                    .and_then(|(cb, _)| cb.completion().ok())
                    .into_iter()
                    .collect();
                self.reaper.release_after(
                    self.event.retained(),
                    self.serial,
                    buffers,
                    Box::new(uses),
                );
            } else {
                self.release_after_gpu(Box::new(uses));
            }
        }
        self.reaper.shutdown();
        // finished marked work frees the token now (retire refreshes `completed` and releases);
        // a marked serial not known finished keeps it until its lease ends
        if self.so_serial.is_some() {
            self.retire();
        }
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    /// OBS1: every variant's stats-line kind is its own name (the Debug text starts with it).
    #[test]
    fn error_kinds_name_their_variant() {
        let all = [
            ExecError::Ring(RingError::BadMagic),
            ExecError::Decode(DecodeError::UnknownOpcode(7)),
            ExecError::UnknownId { op: 1, id: 2 },
            ExecError::WrongKind {
                op: 1,
                id: 2,
                expected: "texture",
            },
            ExecError::DuplicateId { op: 1, id: 2 },
            ExecError::BadValue { op: 1, what: "x" },
            ExecError::UnsupportedFormat { op: 1, format: 3 },
            ExecError::Unsupported { op: 1, what: "x" },
            ExecError::Shader {
                id: 1,
                msg: "x".into(),
            },
            ExecError::Pipeline("x".into()),
            ExecError::Metal {
                op: 1,
                msg: "x".into(),
            },
            ExecError::NoPass { op: 1 },
            ExecError::NoState { op: 1 },
            ExecError::Unbound {
                op: 1,
                what: "x",
                slot: 0,
            },
            ExecError::OutOfRange {
                op: 1,
                what: "x",
                slot: 0,
            },
        ];
        assert_eq!(all.len(), ExecError::KINDS.len());
        for (i, e) in all.iter().enumerate() {
            assert_eq!(e.kind(), i);
            let name = ExecError::KINDS[i];
            let text = format!("{e:?}");
            assert!(
                text.strip_prefix(name)
                    .is_some_and(|r| r.is_empty() || r.starts_with([' ', '('])),
                "{text} vs {name}"
            );
        }
    }
}

#[cfg(test)]
mod sync_cause_tests {
    use super::*;

    #[test]
    fn exec_sync_event_switch_is_on_unless_0() {
        assert!(sync_event_switch(None));
        assert!(!sync_event_switch(Some("0")));
        assert!(sync_event_switch(Some("on")));
        assert!(sync_event_switch(Some("")));
        assert!(sync_event_switch(Some("1")));
    }

    #[test]
    fn late_wake_is_the_time_after_the_gpu_end() {
        assert_eq!(sync_late_ns(10.0, 0.0), 0, "unknown end");
        assert_eq!(
            sync_late_ns(10.0, 10.5),
            0,
            "woke before the end (clock skew)"
        );
        let ns = sync_late_ns(10.0005, 10.0);
        assert!((499_000..=501_000).contains(&ns), "{ns}");
    }

    #[test]
    fn a_copy_written_draw_sync_counts_as_a_draw_too() {
        use vmmate_bstats::col;
        assert_eq!(SyncCause::Draw.columns(), &[col::EXEC_SYNC_DRAW]);
        assert_eq!(
            SyncCause::DrawCopy.columns(),
            &[col::EXEC_SYNC_DRAW, col::EXEC_SYNC_DRAW_COPY]
        );
        for c in [
            SyncCause::Readback,
            SyncCause::StreamOut,
            SyncCause::Texture,
            SyncCause::Present,
            SyncCause::Heap,
            SyncCause::Other,
        ] {
            assert_eq!(c.columns().len(), 1);
        }
        assert!(SyncCause::IndirectMiss.columns().is_empty());
    }
}

#[cfg(test)]
mod empty_pass_tests {
    use super::*;
    use vmmate_gpucmd::cmd::Viewport;

    fn vp(x: f32, y: f32, width: f32, height: f32) -> Viewport {
        Viewport {
            x,
            y,
            width,
            height,
            min_depth: 0.0,
            max_depth: 1.0,
        }
    }

    /// The render area reaches the viewport's far corner (an offset viewport is not clipped
    /// to its size), rounded up to 32-pixel tiles; a negative origin never makes it smaller
    /// than the visible part; degenerate and huge viewports stay inside 1..=MAX.
    #[test]
    fn empty_pass_covers_the_viewport_far_corner() {
        assert_eq!(empty_pass_size(None), (MAX_TEXTURE_DIM, MAX_TEXTURE_DIM));
        assert_eq!(
            empty_pass_size(Some(&vp(0.0, 0.0, 1920.0, 1080.0))),
            (1920, 1088)
        );
        // offset viewport: origin + size, not size alone
        assert_eq!(
            empty_pass_size(Some(&vp(100.0, 50.5, 64.0, 32.0))),
            (192, 96)
        );
        // negative origin: at least the visible part (here more: origin clamped to 0)
        let (w, h) = empty_pass_size(Some(&vp(-10.0, -10.0, 100.0, 100.0)));
        assert!(w >= 90 && h >= 90 && w % 32 == 0 && h % 32 == 0);
        // zero-sized and NaN viewports: one tile, never 0 (Metal rejects an empty area)
        assert_eq!(empty_pass_size(Some(&vp(0.0, 0.0, 0.0, 0.0))), (32, 32));
        assert_eq!(
            empty_pass_size(Some(&vp(f32::NAN, 0.0, f32::NAN, 1.0))),
            (32, 32)
        );
        // beyond the maximum: the maximum
        assert_eq!(
            empty_pass_size(Some(&vp(16000.0, 0.0, 1000.0, f32::INFINITY))),
            (MAX_TEXTURE_DIM, MAX_TEXTURE_DIM)
        );
    }
}

#[cfg(test)]
mod hang_tests {
    use super::hang_miss;

    #[test]
    fn one_long_job_is_not_a_hang() {
        // first miss: suspected only
        let (s, latched) = hang_miss(None, 10);
        assert_eq!((s, latched), ((10, 1), false));
        // the GPU completed work since: suspected again, not latched
        assert_eq!(hang_miss(Some(s), 11), ((11, 1), false));
    }

    #[test]
    fn a_second_miss_without_progress_latches_once() {
        let (s, _) = hang_miss(None, 10);
        let (s, latched) = hang_miss(Some(s), 10);
        assert_eq!((s, latched), ((10, 2), true));
        // later misses (polls) keep it latched and count nothing
        assert_eq!(hang_miss(Some(s), 10), ((10, 2), false));
    }

    #[test]
    fn classic_progress_before_an_mtl4_timeout_does_not_latch() {
        let (s, latched) = hang_miss(None, 5);
        assert_eq!((s, latched), ((5, 1), false));
        let (s, latched) = hang_miss(Some(s), 7);
        assert_eq!((s, latched), ((7, 1), false));
    }
}
