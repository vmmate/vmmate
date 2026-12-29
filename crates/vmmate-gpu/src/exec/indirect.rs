//! Indirect draws on the GPU (protocol 1.24, `Ext::DrawIndirect` / `Ext::DrawIndexedIndirect`;
//! docs/designs/d3d11-indirect.md "GPU indirect draws"). D3D11's DrawInstancedIndirect and
//! DrawIndexedInstancedIndirect arrive with their arguments still in the app's buffer.
//!
//! Metal reads D3D11's argument layouts as they are, but it has no robust buffer access,
//! and every direct draw is checked on the CPU against the bound buffers first (`bind.rs`
//! `prepare`, the index scan). An indirect draw's counts are only on the GPU, so the same
//! checks run there: the CPU computes the limits the bindings allow
//! (`vmmate_gpucmd::indirect::Limits`), a one-threadgroup kernel reads the arguments, checks
//! them (scanning the draw's indices when the vertex buffers do not cover every index the
//! type can hold) and writes them, or the same with instance count 0 when the draw would
//! read outside a buffer, to a transient scratch slot, and the draw reads that slot. The
//! kernel mirrors `vmmate_gpucmd::indirect::{admit_draw, admit_indexed}` line by line.
//!
//! Where the kernel runs: in the batch's prologue when the tessellation hoisting rules allow
//! it (design d3d12.md 12.26: the render encoder stays open; a pass that held indirect draws
//! is predicted, so its next run starts a batch), else on the executor's command buffer,
//! which splits an open render pass (`Stats::indirect_splits`).
//!
//! State the GPU route cannot draw (geometry shaders, stream output and tessellation, which
//! size their work from the counts; strides Metal cannot fetch; index offsets that are not
//! 4-aligned; a kernel that failed to build) takes the CPU route: the executor waits only for pending GPU writes of the
//! argument buffer, reads the arguments and runs the direct draw (`Stats::indirect_cpu`).
//! `VMMATE_D3D11_GPU_INDIRECT=2` takes the CPU route for every indirect draw (A/B runs).
//!
//! Placed buffers (protocol 1.12) take the GPU route like the others: their heaps are created
//! with hazard tracking (vmmate-metal heap.rs), so Metal orders the kernel and the draw
//! against work on any alias, and the hoist check reads [`bind::Buf::last_gpu_write`], which
//! covers writes through every alias (`Stats::indirect_placed` counts them).
//!
//! D3D12 ExecuteIndirect's gate (protocol 1.33, `Ext::IndirectCount`):
//! sent right before each of its indirect draws or dispatches, kept in
//! [`State::count`] for that one command. The kernel reads the count (when there is one)
//! where it is and draws nothing when the command's position is not below it
//! (`vmmate_gpucmd::indirect::counted_in`), or when its vertices or indices times instances
//! pass the gate's work cap (`within_work`, the call's work budget shared per command); the
//! CPU route reads the count as it reads the arguments.

use crate::bind::{self, Range};
use crate::encode::Enc;
use crate::{ExecError, Executor};
use vmmate_gpucmd::indirect::{self as gi, Limits, NO_LIMIT};
use vmmate_metal::{Buffer, ComputePipeline, Primitive};

/// Threads of the validation kernel (one threadgroup; the index scan strides by it).
const THREADS: u32 = 256;
/// The kernel's buffer slots: arguments, output, indices, limits.
const ARGS_SLOT: u32 = 0;
const OUT_SLOT: u32 = 1;
const INDEX_SLOT: u32 = 2;
const LIMITS_SLOT: u32 = 3;
/// The count buffer's word (the dummy buffer without a gate).
const COUNT_SLOT: u32 = 4;
/// The work-cap drop counter ([`State::drops`] word 0; the counted dispatch clamp adds to
/// word 1).
const DROPS_SLOT: u32 = 5;
/// Index bytes the executor scans on the CPU for [`Limits::index_bounds`]; larger index
/// buffers leave the scan to the kernel.
const CPU_BOUNDS_MAX: u64 = 256 << 10;

/// Whether the validation kernel may be hoisted into the prologue, ahead of the batch's earlier
/// work: neither the argument nor the index buffer was written by the GPU in the batch being
/// encoded (`last_writes`: their [`bind::Buf::last_gpu_write`] serials, `encoding`: the
/// batch's serial). A writer the hoisting rules do not see (a vertex-stage UAV) is caught here
/// once it records its serial.
fn hoist_reads_ok(last_writes: impl IntoIterator<Item = u64>, encoding: u64) -> bool {
    last_writes.into_iter().all(|w| w < encoding)
}

/// Scratch bytes per draw (20 used; the ring hands out 256-aligned offsets).
const SCRATCH: usize = 32;

const KERNEL: &str = r#"#include <metal_stdlib>
using namespace metal;
// Limits words (vmmate_gpucmd::indirect::Limits::to_words): vertices, index elements,
// index base, index size (0: not indexed), strip, per-instance slots, then (rate, elements)
// per per-instance slot (16 pairs), then the whole buffer's index bounds (known, lo, hi),
// the count gate (lim[41], lim[42]), the work cap (lim[43]) and D3D12 ExecuteIndirect's
// per-call pass (lim[44], lim[45]: record and output strides in words; threadgroup grp
// validates the record grp records on into the output grp strides on, as position
// lim[42] + grp; Limits::for_record).
kernel void vmm_indirect_draw(device const uint *args [[buffer(0)]],
                              device uint *out [[buffer(1)]],
                              device const uchar *ib [[buffer(2)]],
                              constant uint *lim [[buffer(3)]],
                              device const uint *cnt [[buffer(4)]],
                              device atomic_uint *drops [[buffer(5)]],
                              uint tid [[thread_index_in_threadgroup]],
                              uint grp [[threadgroup_position_in_grid]]) {
    device const uint *rec = args + grp * lim[44];
    device uint *dst = out + grp * lim[45];
    uint position = lim[42] + grp;
    threadgroup uint los[256];
    threadgroup uint his[256];
    threadgroup uint anys[256];
    threadgroup uint a[5];
    threadgroup uint gate_out;
    uint vertices = lim[0], index_elems = lim[1], index_base = lim[2], size = lim[3];
    uint strip = lim[4], islots = min(lim[5], 16u);
    bool indexed = size != 0;
    uint n = indexed ? 5u : 4u;
    // the arguments are read once: every thread checks, and thread 0 writes, these words
    // (the app's buffer may change under the kernel)
    if (tid == 0) {
        for (uint w = 0; w < n; w++) {
            a[w] = rec[w];
        }
        // the count is read once too, so every thread takes the same branches
        // the work cap (lim[43], 0: none): vertices or indices x instances
        bool over = lim[43] != 0 && ulong(a[0]) * ulong(a[1]) > ulong(lim[43]);
        gate_out = ((lim[41] != 0 && cnt[0] <= position) || over) ? 1u : 0u;
        if (over) {
            atomic_fetch_add_explicit(drops, 1u, memory_order_relaxed);
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint count = a[0], instances = a[1], start = a[2];
    long bv = indexed ? long(as_type<int>(a[3])) : 0;
    uint start_instance = a[n - 1];
    // D3D12 ExecuteIndirect's count gate (lim[41] set, position this command's):
    // a command at or past the count draws nothing (the same for every thread)
    bool ok = gate_out == 0;
    bool scan = false;
    if (ok && count != 0 && instances != 0) {
        for (uint s = 0; s < islots; s++) {
            ulong rate = max(lim[6 + 2 * s], 1u);
            if (ulong(start_instance) + ulong(instances - 1) / rate >= ulong(lim[7 + 2 * s])) {
                ok = false;
            }
        }
        if (!indexed) {
            if (vertices != 0xffffffffu && ulong(start) + ulong(count - 1) >= ulong(vertices)) {
                ok = false;
            }
        } else if ((size != 2 && size != 4) || ulong(start) + ulong(count) > ulong(index_elems)) {
            ok = false;
        } else if (ok && vertices != 0xffffffffu) {
            long maxi = (size == 2 ? 0xffffl : 0xffffffffl) - long(strip);
            scan = !(bv >= 0 && maxi + bv < long(vertices))
                && !(lim[38] != 0 && long(lim[39]) + bv >= 0 && long(lim[40]) + bv < long(vertices));
        }
    }
    // every thread reaches the barrier (the branches above are uniform)
    uint lo = 0xffffffffu, hi = 0;
    uint any = 0;
    if (scan) {
        uint cut = size == 2 ? 0xffffu : 0xffffffffu;
        ulong first = ulong(index_base) + ulong(start);
        for (ulong i = tid; i < ulong(count); i += 256) {
            uint v = size == 2 ? uint(((device const ushort *)ib)[first + i])
                               : ((device const uint *)ib)[first + i];
            if (strip != 0 && v == cut) {
                continue;
            }
            any = 1;
            lo = min(lo, v);
            hi = max(hi, v);
        }
    }
    los[tid] = lo;
    his[tid] = hi;
    anys[tid] = any;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (tid != 0) {
        return;
    }
    if (scan) {
        for (uint t = 1; t < 256; t++) {
            lo = min(lo, los[t]);
            hi = max(hi, his[t]);
            any |= anys[t];
        }
        if (any != 0 && (long(lo) + bv < 0 || long(hi) + bv >= long(vertices))) {
            ok = false;
        }
    }
    for (uint w = 0; w < n; w++) {
        dst[w] = a[w];
    }
    if (!ok) {
        dst[1] = 0;
    }
}
"#;

/// `VMMATE_D3D11_GPU_INDIRECT=2`: every indirect draw takes the CPU route (A/B runs).
fn cpu_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_D3D11_GPU_INDIRECT").is_ok_and(|v| v == "2"))
}

/// The executor's indirect-draw state.
#[derive(Default)]
pub(crate) struct State {
    /// The validation kernel, built on first use.
    kernel: Option<ComputePipeline>,
    /// It failed to build (logged once): every indirect draw takes the CPU route.
    kernel_failed: bool,
    /// Scratch for the validated arguments (reused once the serial that read it completed).
    pub(crate) scratch: crate::ring::Transient,
    /// The validated arguments of the draw `Executor::draw` is encoding now.
    pub(crate) args: Option<Validated>,
    /// The GPU-route draw whose pipeline `Executor::update_pipeline` is choosing now (argument
    /// buffer, offset, indexed): read on a cache miss, before any compile ([`Executor::args_empty`]).
    pub(crate) miss_args: Option<(std::sync::Arc<bind::Buf>, u32, bool)>,
    /// The count gate (`Ext::IndirectCount`) for the indirect draw or dispatch that follows;
    /// taken by it, cleared by any other command.
    pub(crate) count: Option<Pending>,
    /// Commands the kernels dropped for their work cap (two u32 the GPU adds to: draws,
    /// dispatches), made with the first gated command.
    pub(crate) drops: Option<Buffer>,
    /// The same on the executor's CPU routes.
    cpu_work_drops: u64,
    /// The first work-cap drop was logged.
    drop_logged: bool,
    /// D3D12 ExecuteIndirect calls (protocol 1.34, `exec/roots.rs`).
    pub(crate) roots: crate::exec::roots::Roots,
}

impl State {
    /// Commands dropped for their work cap so far (GPU drops by command buffers that
    /// completed; later ones may still add).
    pub(crate) fn work_drops(&self) -> u64 {
        let gpu = self.drops.as_ref().map_or(0, |b| {
            // SAFETY: a live shared-storage buffer of 16 bytes (page aligned) the GPU only
            // adds to atomically; no CPU code writes it.
            let w = |i: usize| unsafe {
                std::sync::atomic::AtomicU32::from_ptr(b.contents().cast::<u32>().add(i))
                    .load(std::sync::atomic::Ordering::Relaxed)
            };
            u64::from(w(0)) + u64::from(w(1))
        });
        gpu + self.cpu_work_drops
    }
}

/// [`State::count`]: a gate, or one that could not be read (its command runs nothing).
pub(crate) enum Pending {
    Gate(Gate),
    Refused,
}

impl Executor {
    /// Logs the first command a work cap dropped (once per executor; the kernels count on
    /// the GPU, so it shows at a later gated command), and makes the counter buffer.
    fn note_work_drops(&mut self) {
        if self.indirect.drops.is_none() {
            match self.device.new_buffer_with_bytes(&[0; 16]) {
                Ok(b) => self.indirect.drops = Some(b),
                Err(e) => eprintln!("vmmate-gpu: indirect drop counter: {e}"),
            }
        }
        if !self.indirect.drop_logged {
            let n = self.indirect.work_drops();
            if n != 0 {
                self.indirect.drop_logged = true;
                eprintln!(
                    "vmmate-gpu: ExecuteIndirect: {n} command(s) over their work cap ran nothing \
                     (VMMATE_D3D12_GPU_INDIRECT; Stats::indirect_work_dropped)"
                );
            }
        }
    }

    /// Takes the pending gate for the indirect command being run: Err(()) when it was
    /// refused (the command runs nothing, counted).
    pub(crate) fn take_gate(&mut self) -> Result<Option<Gate>, ()> {
        match self.indirect.count.take() {
            None => Ok(None),
            Some(Pending::Gate(g)) => {
                self.note_work_drops();
                Ok(Some(g))
            }
            Some(Pending::Refused) => {
                self.stats.indirect_gated_out += 1;
                Err(())
            }
        }
    }
}

/// D3D12 ExecuteIndirect's gate: the command runs when the u32 at the count's offset of its
/// buffer (when there is one) is greater than `index`, and its work is within `work` (0: no
/// cap).
pub(crate) struct Gate {
    pub(crate) count: Option<(std::sync::Arc<bind::Buf>, u32)>,
    pub(crate) index: u32,
    pub(crate) work: u32,
}

impl Gate {
    /// The count's buffer and offset as a kernel binds them (the dummy without a count).
    pub(crate) fn binding<'a>(&'a self, dummy: &'a Buffer) -> (&'a Buffer, usize) {
        match &self.count {
            Some((b, o)) => (&b.buffer, *o as usize),
            None => (dummy, 0),
        }
    }

    /// Whether any buffer it reads is placed in a heap.
    pub(crate) fn placed(&self) -> bool {
        self.count.as_ref().is_some_and(|(b, _)| b.heap.is_some())
    }
}

/// Arguments the kernel wrote: where, and whether the draw is indexed.
pub(crate) struct Validated {
    buffer: Buffer,
    offset: usize,
    indexed: bool,
}

/// The draw of `a` (from `Executor::draw`, after the bindings were sent).
pub(crate) fn encode(
    e: &mut dyn Enc,
    prim: Primitive,
    a: &Validated,
    ib: Option<&bind::IndexBinding>,
) -> Result<(), ()> {
    let indices = match (a.indexed, ib) {
        (false, _) => None,
        (true, Some(ib)) => Some((ib.ty, &ib.buffer.buffer, ib.offset as usize)),
        (true, None) => return Err(()),
    };
    e.draw_indirect(prim, (&a.buffer, a.offset), indices);
    Ok(())
}

impl Executor {
    /// Ext::IndirectCount: the gate of the next command, which must be an indirect draw or
    /// dispatch (the main loop clears it before any other).
    pub(crate) fn indirect_count(
        &mut self,
        op: u16,
        buffer: u32,
        offset: u32,
        index: u32,
        work: u32,
    ) -> Result<(), ExecError> {
        // a gate that cannot be read refuses its command (fails closed): the next indirect
        // command then runs nothing instead of every planned record
        self.indirect.count = Some(Pending::Refused);
        let count = if buffer == 0 {
            None
        } else {
            let buf = self.buffer(op, buffer)?;
            if !offset.is_multiple_of(4) || u64::from(offset) + 4 > buf.len {
                return Err(ExecError::OutOfRange {
                    op,
                    what: "indirect count",
                    slot: 0,
                });
            }
            Some((buf, offset))
        };
        self.indirect.count = Some(Pending::Gate(Gate { count, index, work }));
        Ok(())
    }

    /// Whether a gate's command runs, read on the CPU (waits only for pending GPU writes of
    /// the count buffer): the CPU routes'.
    pub(crate) fn gate_on_cpu(&mut self, op: u16, g: &Gate) -> Result<bool, ExecError> {
        let Some((buf, offset)) = g.count.as_ref() else {
            return Ok(true);
        };
        self.cpu_current(op, buf, crate::SyncCause::Readback)?;
        let mut w = [0u8; 4];
        buf.buffer
            .read(*offset as usize, &mut w)
            .map_err(|_| ExecError::OutOfRange {
                op,
                what: "indirect count",
                slot: 0,
            })?;
        Ok(gi::counted_in(u32::from_le_bytes(w), g.index))
    }

    /// Ext::DrawIndirect (`indexed` false) and Ext::DrawIndexedIndirect.
    pub(crate) fn draw_indirect(
        &mut self,
        op: u16,
        buffer: u32,
        offset: u32,
        indexed: bool,
    ) -> Result<(), ExecError> {
        let len = if indexed {
            gi::DRAW_INDEXED_LEN
        } else {
            gi::DRAW_LEN
        };
        let Ok(gate) = self.take_gate() else {
            return Ok(());
        };
        let b = self.buffer(op, buffer)?;
        if !offset.is_multiple_of(4) || u64::from(offset) + u64::from(len) > b.len {
            return Err(ExecError::OutOfRange {
                op,
                what: "indirect arguments",
                slot: 0,
            });
        }
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            if gate.is_none() {
                self.end_indirect_call();
            }
            return Ok(());
        }
        // a D3D12 ExecuteIndirect call's command: its record's root arguments bound
        if !self.call_record(op, gate.as_ref().map(|g| g.index), &b, offset, len)? {
            return Ok(());
        }
        if self.pass.is_none() {
            return Err(ExecError::NoPass { op });
        }
        let Some(st) = self.bind.state.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        // geometry, stream output and tessellation size their work from the counts; a
        // broken stage drops the draw (the direct draw counts it)
        let emulated = self.bind.gs.is_some()
            || self.bind.so.is_some()
            || self.bind.tess.is_some()
            || self.bind.gs_broken
            || self.bind.tess_broken
            || crate::tess::patch_points(st.topology).is_some();
        let strip = matches!(
            st.primitive,
            Primitive::LineStrip | Primitive::TriangleStrip
        );
        let placed = b.heap.is_some()
            || gate.as_ref().is_some_and(Gate::placed)
            || (indexed && (self.bind.ib.as_ref()).is_some_and(|i| i.buffer.heap.is_some()));
        if cpu_only() || emulated || self.indirect.kernel_failed {
            return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
        }
        // as the direct draw: a SampleMask without any of the pass's samples draws nothing
        // (stream output, which still streams, took the CPU route above)
        if self
            .pass
            .as_ref()
            .is_some_and(|p| st.sample_mask & p.sample_bits() == 0)
        {
            return Ok(());
        }
        self.lazy_depth_check_draw(op)?;
        if self.bind.pipe_dirty {
            self.indirect.miss_args = Some((b.clone(), offset, indexed));
            let drawn = self.update_pipeline(op);
            self.indirect.miss_args = None;
            if !drawn? {
                return Ok(());
            }
        }
        let Some(p) = self.bind.pipeline.clone() else {
            return Err(ExecError::NoState { op });
        };
        if p.mesh.is_some() || p.tess.is_some() {
            return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
        }
        // the limits the bindings allow (None: state the direct draw repacks, realigns or
        // refuses on the CPU)
        let mut l = Limits {
            vertices: NO_LIMIT,
            ..Default::default()
        };
        for s in (0..gi::SLOTS).filter(|s| p.used_slots & (1 << s) != 0) {
            let Some(vb) = self.bind.vbs[s].as_ref() else {
                return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
            };
            if bind::needs_restride(vb.stride) {
                return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
            }
            let n = gi::elements(vb.end(), vb.offset, vb.stride, p.need[s]);
            if p.per_instance & (1 << s) != 0 {
                l.push_instance_slot(p.rate[s], n);
            } else {
                l.vertices = l.vertices.min(n);
            }
        }
        if indexed {
            let Some(ib) = self.bind.ib.as_ref() else {
                return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
            };
            if ib.size == 0 || !ib.offset.is_multiple_of(4) || !ib.offset.is_multiple_of(ib.size) {
                return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
            }
            // a binding at or past the buffer's end never reaches Metal as indexBufferOffset:
            // dropped with robust_vertex on; CPU route when off (refuses non-empty, empty no-op)
            if u64::from(ib.offset) >= ib.buffer.len {
                if self.bind.robust_vertex {
                    self.stats.indirect_dropped += 1;
                    return Ok(());
                }
                return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
            }
            l.index_size = ib.size;
            l.index_base = ib.offset / ib.size;
            l.index_elems = (ib.buffer.len.saturating_sub(u64::from(ib.offset))
                / u64::from(ib.size))
            .min(u64::from(u32::MAX)) as u32;
            l.strip = u32::from(strip);
            // CPU-current contents: the whole buffer's bounds (cached per version) usually
            // spare the kernel its scan; not when the type already admits every index (no
            // scan anyway), nor for big buffers (a streaming buffer would be rescanned whole
            // on this thread at every version: the GPU scans the draw's range instead)
            let type_fits = ib.size == 2 && l.vertices > 0xffff;
            let small = u64::from(l.index_elems) * u64::from(ib.size) <= CPU_BOUNDS_MAX;
            if !type_fits
                && small
                && !ib.buffer.external
                && ib.buffer.last_gpu_write_for_read() <= self.completed
            {
                let (off, n) = (ib.offset as usize, l.index_elems as usize);
                let mut scanned = 0;
                let bounds = bind::index_bounds(&ib.buffer, off, n, ib.size, strip, &mut scanned);
                self.bind.ib_bounds_queries += 1;
                self.bind.ib_indices_scanned += scanned;
                if let Some((lo, hi)) = bounds {
                    l.index_bounds = [1, lo, hi];
                }
            }
        }
        // a slot that holds no element: every non-empty draw would read outside it (the
        // direct draw refuses those; the one-element draw below would too)
        if let Some(g) = gate.as_ref() {
            l.count_gate = [u32::from(g.count.is_some()), g.index];
            l.work = g.work;
        }
        let n = l.instance_slots as usize;
        if l.vertices == 0 || l.instances[..n].iter().any(|&[_, e]| e == 0) {
            self.stats.indirect_dropped += 1;
            return Ok(());
        }
        let ib = if indexed {
            self.bind.ib.as_ref().map(|i| i.buffer.buffer.clone())
        } else {
            None
        };
        let words: Vec<u8> = l.to_words().iter().flat_map(|w| w.to_le_bytes()).collect();
        let metal = |msg| ExecError::Metal { op, msg };
        if self.indirect.kernel.is_none() {
            let _pool = vmmate_metal::Pool::new();
            let built = self.device.compile(KERNEL).and_then(|lib| {
                let k = self
                    .device
                    .new_compute_pipeline(&lib.function("vmm_indirect_draw")?)?;
                if k.max_threads() < THREADS as usize {
                    return Err("thread group of 256 not available".to_string());
                }
                Ok(k)
            });
            match built {
                Ok(k) => self.indirect.kernel = Some(k),
                Err(m) => {
                    eprintln!("vmmate-gpu: indirect draw kernel failed ({m}): CPU route");
                    self.indirect.kernel_failed = true;
                    return self.indirect_on_cpu(op, &b, offset, indexed, gate.as_ref());
                }
            }
        }
        // where the kernel runs: in the prologue when the hoisting rules allow it (the open
        // render encoder stays open), else on the executor's buffer, which splits an open pass
        let ib_write = (self.bind.ib.as_ref())
            .filter(|_| indexed)
            .map(|i| i.buffer.last_gpu_write());
        let count_write = (gate.as_ref())
            .and_then(|g| g.count.as_ref())
            .map(|(b, _)| b.last_gpu_write());
        let writes = std::iter::once(b.last_gpu_write())
            .chain(ib_write)
            .chain(count_write);
        let hoist = self.tess_hoistable() && hoist_reads_ok(writes, self.encoding_serial());
        // in a D3D12 ExecuteIndirect call, a kernel that would split the pass validates the
        // whole chunk of records at once instead (one split per chunk)
        if !hoist
            && let Some(v) = self.call_validated(op, &b, indexed, &l, ib.as_ref(), gate.as_ref())?
        {
            return self.draw_validated(op, v, gate.as_ref(), placed);
        }
        if !hoist && self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Compute);
            self.end_encoder();
            self.stats.indirect_splits += 1;
        }
        // the pass may hold more: its next run starts a batch they can be hoisted into
        self.tess_hoist.seen = true;
        if !hoist {
            // the executor's own buffer (cuts an open job: it is enqueued before it)
            self.command_buffer();
        }
        // (after the cut: the scratch belongs to the buffer the draw is encoded into)
        let (encoding, completed) = (self.encoding_serial(), self.completed);
        let (out, at) = self
            .indirect
            .scratch
            .alloc(&self.device, SCRATCH, encoding, completed)
            .map_err(metal)?;
        let Some(k) = self.indirect.kernel.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        let e = if hoist {
            // a new prologue compute encoder gets an epoch of its own (`dheap` hazard sets
            // are declared per encoder: a hoisted tessellation pre-pass joining it must not
            // take an earlier encoder's declarations for its own)
            if !self.batch.prologue.as_ref().is_some_and(|p| p.in_compute()) {
                self.tess_hoist.prologue_encoders += 1;
            }
            let (e, fresh) =
                self.batch
                    .prologue_compute(&self.queue, &mut self.copies, self.cb.as_ref());
            // the slots this binds stay bound for the next hoisted tessellation pre-pass,
            // which unbinds those it does not bind itself
            let mine = (1u64 << ARGS_SLOT)
                | (1 << OUT_SLOT)
                | (1 << INDEX_SLOT)
                | (1 << LIMITS_SLOT)
                | (1 << COUNT_SLOT)
                | (1 << DROPS_SLOT);
            self.tess_hoist.bound.0 = if fresh {
                mine
            } else {
                self.tess_hoist.bound.0 | mine
            };
            if fresh {
                self.tess_hoist.bound.1 = 0;
            }
            self.stats.indirect_hoisted += 1;
            e
        } else {
            self.compute.all_dirty();
            let Some(cb) = self.cb.as_mut() else {
                return Err(ExecError::NoPass { op });
            };
            cb.compute()
        };
        e.set_pipeline(k);
        e.set_buffer(ARGS_SLOT, &b.buffer, offset as usize)
            .map_err(metal)?;
        e.set_buffer(OUT_SLOT, &out, at).map_err(metal)?;
        e.set_buffer(INDEX_SLOT, ib.as_ref().unwrap_or(&self.dummy), 0)
            .map_err(metal)?;
        e.set_bytes(LIMITS_SLOT, &words).map_err(metal)?;
        let (cb, co) = gate
            .as_ref()
            .map_or((&self.dummy, 0), |g| g.binding(&self.dummy));
        e.set_buffer(COUNT_SLOT, cb, co).map_err(metal)?;
        e.set_buffer(
            DROPS_SLOT,
            self.indirect.drops.as_ref().unwrap_or(&self.dummy),
            0,
        )
        .map_err(metal)?;
        e.dispatch((1, 1, 1), (THREADS, 1, 1));
        if !hoist {
            self.compute.all_dirty();
        }
        let v = Validated {
            buffer: out,
            offset: at,
            indexed,
        };
        self.draw_validated(op, v, gate.as_ref(), placed)
    }

    /// The draw of validated arguments: everything count-free (pipeline, bindings, UAV and
    /// heap tracking) as a direct draw of one vertex and instance, whose fetches the limits
    /// cover; `Executor::draw` encodes the indirect draw in place of the direct one.
    fn draw_validated(
        &mut self,
        op: u16,
        v: Validated,
        gate: Option<&Gate>,
        placed: bool,
    ) -> Result<(), ExecError> {
        self.indirect.args = Some(v);
        let r = self.draw(op, Range::Vertices { start: 0, count: 1 }, (0, 1), 0);
        self.indirect.args = None;
        if r.is_ok() {
            self.stats.indirect_gpu += 1;
            if gate.is_some_and(|g| g.count.is_some()) {
                self.stats.indirect_gated += 1;
            }
            if placed {
                self.stats.indirect_placed += 1;
            }
        }
        r
    }

    /// Whether the GPU-route draw `miss_args` names draws nothing, read before its pipeline is
    /// compiled (a cache miss only): its raw arguments, as the GPU left them (waiting only for
    /// a pending GPU write of the buffer, counted in `indirect_miss_syncs`), by the readback
    /// route's rule (`is_empty`). The validation kernel only lowers the instance count, so
    /// empty raw arguments draw nothing on the GPU either.
    pub(crate) fn args_empty(
        &mut self,
        op: u16,
        (b, offset, indexed): &(std::sync::Arc<bind::Buf>, u32, bool),
    ) -> Result<bool, ExecError> {
        if b.last_gpu_write_for_read() > self.completed {
            self.stats.indirect_miss_syncs += 1;
        }
        self.cpu_current(op, b, crate::SyncCause::IndirectMiss)?;
        let mut w = [0u8; gi::DRAW_INDEXED_LEN as usize];
        let n = if *indexed {
            gi::DRAW_INDEXED_LEN
        } else {
            gi::DRAW_LEN
        } as usize;
        b.buffer
            .read(*offset as usize, &mut w[..n])
            .map_err(|_| ExecError::OutOfRange {
                op,
                what: "indirect arguments",
                slot: 0,
            })?;
        Ok(if *indexed {
            gi::DrawIndexed::parse(&w).is_some_and(|a| a.is_empty())
        } else {
            gi::Draw::parse(&w).is_some_and(|a| a.is_empty())
        })
    }

    /// In a D3D12 ExecuteIndirect call (`exec/roots.rs`): the validated arguments of the
    /// gated draw's record, the kernel run once over the chunk of records holding it on the
    /// executor's command buffer (`Limits::records`: threadgroup `g` validates record
    /// `start + g` as position `start + g`, limits `l` being the call's state, the same for
    /// every record). None without a call (or a draw that is not the call's own).
    fn call_validated(
        &mut self,
        op: u16,
        b: &std::sync::Arc<bind::Buf>,
        indexed: bool,
        l: &Limits,
        ib: Option<&Buffer>,
        gate: Option<&Gate>,
    ) -> Result<Option<Validated>, ExecError> {
        let (Some(g), Some(c)) = (gate, self.indirect.roots.call.as_ref()) else {
            return Ok(None);
        };
        if !std::sync::Arc::ptr_eq(b, &c.args) {
            return Ok(None);
        }
        let index = g.index;
        self.call_chunk(op, index)?;
        let Some(c) = self.indirect.roots.call.as_ref() else {
            return Ok(None);
        };
        let Some(k) = c.chunk.as_ref() else {
            return Ok(None);
        };
        let slot = |base: usize| base + (index - k.start) as usize * SCRATCH;
        if let Some((buffer, base)) = &k.validated {
            return Ok(Some(Validated {
                buffer: buffer.clone(),
                offset: slot(*base),
                indexed,
            }));
        }
        let (start, n) = (k.start, k.n);
        let mut l = *l;
        l.count_gate[1] = start;
        l.records = [c.stride / 4, (SCRATCH / 4) as u32];
        let records = u64::from(c.first) + u64::from(start) * u64::from(c.stride) + u64::from(c.at);
        let metal = |msg| ExecError::Metal { op, msg };
        let records = usize::try_from(records).map_err(|_| ExecError::OutOfRange {
            op,
            what: "indirect arguments",
            slot: 0,
        })?;
        let args = c.args.clone();
        let words: Vec<u8> = l.to_words().iter().flat_map(|w| w.to_le_bytes()).collect();
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Compute);
            self.end_encoder();
            self.stats.indirect_splits += 1;
        }
        self.command_buffer();
        // the chunk's own buffer, retired by serial with the chunk (its draws may be encoded
        // into later command buffers)
        let out = self
            .pool
            .take(&self.device, n as usize * SCRATCH)
            .map_err(metal)?;
        let at = 0;
        let Some(kernel) = self.indirect.kernel.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        self.compute.all_dirty();
        let Some(cb) = self.cb.as_mut() else {
            return Err(ExecError::NoPass { op });
        };
        let e = cb.compute();
        e.set_pipeline(kernel);
        e.set_buffer(ARGS_SLOT, &args.buffer, records)
            .map_err(metal)?;
        e.set_buffer(OUT_SLOT, &out, at).map_err(metal)?;
        e.set_buffer(INDEX_SLOT, ib.unwrap_or(&self.dummy), 0)
            .map_err(metal)?;
        e.set_bytes(LIMITS_SLOT, &words).map_err(metal)?;
        let (cnt, co) = g.binding(&self.dummy);
        e.set_buffer(COUNT_SLOT, cnt, co).map_err(metal)?;
        e.set_buffer(
            DROPS_SLOT,
            self.indirect.drops.as_ref().unwrap_or(&self.dummy),
            0,
        )
        .map_err(metal)?;
        e.dispatch((n, 1, 1), (THREADS, 1, 1));
        self.compute.all_dirty();
        self.stats.indirect_call_validations += 1;
        let base = at;
        if let Some(k) = (self.indirect.roots.call.as_mut()).and_then(|c| c.chunk.as_mut()) {
            k.validated = Some((out.clone(), base));
        }
        Ok(Some(Validated {
            buffer: out,
            offset: base + (index - start) as usize * SCRATCH,
            indexed,
        }))
    }

    /// The CPU route: the arguments as the GPU left them (waits only when work that
    /// writes the buffer is pending), drawn as the direct draw.
    fn indirect_on_cpu(
        &mut self,
        op: u16,
        b: &bind::Buf,
        offset: u32,
        indexed: bool,
        gate: Option<&Gate>,
    ) -> Result<(), ExecError> {
        if let Some(g) = gate
            && !self.gate_on_cpu(op, g)?
        {
            self.stats.indirect_gated_out += 1;
            return Ok(());
        }
        self.cpu_current(op, b, crate::SyncCause::Readback)?;
        let mut w = [0u8; gi::DRAW_INDEXED_LEN as usize];
        let n = if indexed {
            gi::DRAW_INDEXED_LEN
        } else {
            gi::DRAW_LEN
        } as usize;
        b.buffer
            .read(offset as usize, &mut w[..n])
            .map_err(|_| ExecError::OutOfRange {
                op,
                what: "indirect arguments",
                slot: 0,
            })?;
        self.stats.indirect_cpu += 1;
        // the gate's work cap (the kernel's rule): the first two words, vertices or indices
        // and instances, in both layouts
        let work = gate.map_or(0, |g| g.work);
        let dims = [
            u32::from_le_bytes([w[0], w[1], w[2], w[3]]),
            u32::from_le_bytes([w[4], w[5], w[6], w[7]]),
        ];
        if !gi::within_work(work, &dims) {
            self.stats.indirect_gated_out += 1;
            self.indirect.cpu_work_drops += 1;
            return Ok(());
        }
        if indexed {
            let Some(a) = gi::DrawIndexed::parse(&w) else {
                return Ok(());
            };
            if a.indices == 0 || a.instances == 0 {
                return Ok(());
            }
            let range = Range::Indexed {
                start: a.start_index,
                count: a.indices,
                base_vertex: a.base_vertex,
            };
            self.draw(op, range, (a.start_instance, a.instances), a.base_vertex)
        } else {
            let Some(a) = gi::Draw::parse(&w) else {
                return Ok(());
            };
            if a.vertices == 0 || a.instances == 0 {
                return Ok(());
            }
            let range = Range::Vertices {
                start: a.start_vertex,
                count: a.vertices,
            };
            self.draw(op, range, (a.start_instance, a.instances), 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::hoist_reads_ok;

    #[test]
    fn written_in_this_batch_is_never_hoisted() {
        // batch serial 8: writes recorded in it (8) or later forbid the hoist; earlier ones
        // (completed or in earlier command buffers, ordered before the prologue) do not
        assert!(hoist_reads_ok([0, 7], 8));
        assert!(!hoist_reads_ok([8], 8));
        assert!(!hoist_reads_ok([3, 8], 8), "the index buffer alone");
        assert!(!hoist_reads_ok([9, 0], 8));
        assert!(hoist_reads_ok([], 8));
    }
}
