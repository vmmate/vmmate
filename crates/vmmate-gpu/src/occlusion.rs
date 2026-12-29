//! Occlusion queries counted by the GPU (docs/designs/gpu-occlusion.md):
//! the executor side of `Ext::Occlusion` (protocol `vmmate_gpucmd::MINOR_OCCLUSION`).
//!
//! The producer registers its result cells once (producer memory, wrapped without a copy). The
//! pure [`Tracker`] decides which visibility-buffer slot each render encoder's draws count into
//! while which queries are active; this module attaches the command buffer's visibility buffer
//! to its render passes, sets the encoder's visibility result mode before a draw, and before the
//! command buffer is committed encodes one `vmm_occl_sum` dispatch that adds each query's slots
//! into its cell. `Copy` (D3D12 ResolveQueryData) blits cells into a buffer after those sums.
//! Nothing here waits for the GPU.

use crate::{ExecError, Executor};
use vmmate_gpucmd::occlusion::{Dst, Mode, Occlusion, SLOTS, Tracker};
use vmmate_metal::{Buffer, ComputePipeline, VisibilityMode};

/// Command buffers without an active query after which passes stop carrying the visibility
/// buffer (a tracked buffer every render encoder writes orders the encoders: MoltenVK PR #2604).
const DECAY: u32 = 120;

const SUM: &str = "#include <metal_stdlib>
using namespace metal;
struct E { uint cell; uint first; uint count; uint flags; };
// One thread per query (vmmate_gpucmd::occlusion::apply): n = (entries, slot list length,
// visibility slots, cells).
kernel void vmm_occl_sum(device const ulong *vis [[buffer(0)]], device const E *es [[buffer(1)]],
                         device const uint *slots [[buffer(2)]], device ulong *cells [[buffer(3)]],
                         constant uint4 &n [[buffer(4)]], uint i [[thread_position_in_grid]]) {
    if (i >= n.x) return;
    E e = es[i];
    if (e.cell >= n.w) return;
    bool bin = (e.flags & 2u) != 0u;
    ulong v;
    if ((e.flags & 4u) != 0u) {
        v = bin ? 1ul : 16588800ul;
    } else {
        v = (e.flags & 1u) != 0u ? 0ul : cells[e.cell];
        uint first = min(e.first, n.y);
        uint end = first + min(e.count, n.y - first);
        for (uint k = first; k < end; k++) {
            uint s = slots[k];
            if (s < n.z) v += vis[s];
        }
        if (bin) v = min(v, 1ul);
    }
    cells[e.cell] = v;
}
";

pub(crate) struct Occl {
    pub(crate) tracker: Tracker,
    /// The producer's cells (its memory, no copy).
    cells: Buffer,
    /// The visibility buffer of the command buffer being encoded.
    vis: Option<Buffer>,
    /// Visibility buffers to reuse once the command buffer that last used them completed:
    /// (its serial, buffer).
    spare: Vec<(u64, Buffer)>,
    sum: Option<ComputePipeline>,
    /// The 8-byte visibility buffer of a sum with nothing counted (saturated or empty
    /// queries only).
    empty: Option<Buffer>,
    /// Command buffers committed since one had an active query.
    idle: u32,
    /// `VMMATE_GPU_OCCLUSION=2`: sum after every render encoder that counted, inside the
    /// same command buffer (MoltenVK's and ANGLE's shape; the fallback if Metal resets the
    /// visibility results of earlier encoders at a pass boundary).
    per_encoder: bool,
}

/// Spare visibility buffers kept (about the command buffers in flight).
const SPARE: usize = 4;

fn vis_mode(m: Mode) -> VisibilityMode {
    match m {
        Mode::Disabled => VisibilityMode::Disabled,
        Mode::Boolean => VisibilityMode::Boolean,
        Mode::Counting => VisibilityMode::Counting,
    }
}

impl Executor {
    /// One `Ext::Occlusion`.
    pub(crate) fn occlusion(&mut self, op: u16, o: Occlusion) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        if let Occlusion::Cells { addr, len } = o {
            if self.foreign_producer {
                return Err(bad("producer memory is not reachable from the GPU process"));
            }
            if self.occl.is_some() {
                return Err(bad("a second occlusion cell region"));
            }
            // SAFETY: protocol contract (`Occlusion::Cells`): `addr..addr + len` is page-aligned
            // producer memory of this process (decoder) that the producer keeps while the
            // stream lives.
            let cells = unsafe {
                self.device
                    .new_buffer_no_copy(addr as *mut u8, len as usize)
            }
            .map_err(|msg| ExecError::Metal { op, msg })?;
            self.occl = Some(Box::new(Occl {
                tracker: Tracker::new((len / 8) as u32),
                cells,
                vis: None,
                spare: Vec::new(),
                sum: None,
                empty: None,
                idle: 0,
                per_encoder: vmmate_brand::var("VMMATE_GPU_OCCLUSION").as_deref() == Ok("2"),
            }));
            return Ok(());
        }
        let Some(occl) = self.occl.as_mut() else {
            return Err(bad("occlusion query without a cell region"));
        };
        match o {
            Occlusion::Cells { .. } => unreachable!("handled above"),
            Occlusion::Begin { cell, binary } => {
                occl.tracker.begin(cell, binary);
                occl.idle = 0;
                Ok(())
            }
            Occlusion::End { cell } => {
                occl.tracker.end(cell);
                Ok(())
            }
            Occlusion::Copy { first, count, dst } => self.occlusion_copy(op, first, count, dst),
        }
    }

    /// The visibility buffer the pass about to open carries (None: none).
    pub(crate) fn occlusion_pass(&mut self) -> Option<Buffer> {
        let completed = self.completed;
        let device = &self.device;
        let ordered = self.untracked;
        let attach = self.occl.as_mut().and_then(|o| {
            if !o.tracker.active() && o.idle > DECAY {
                return None;
            }
            if o.vis.is_none() {
                o.vis = match o.spare.iter().position(|s| s.0 <= completed) {
                    Some(i) => Some(o.spare.swap_remove(i).1),
                    // G1: each pass writes its own slots; the sums wait on all of them
                    None if ordered => device
                        .new_buffer_ordered(
                            SLOTS as usize * 8,
                            vmmate_metal::untracked::Hazards::Disjoint,
                        )
                        .ok(),
                    None => device.new_buffer(SLOTS as usize * 8).ok(),
                };
            }
            o.vis.clone()
        });
        if attach.is_some() {
            self.stats.occl_passes += 1;
        }
        attach
    }

    /// Before a draw into the open render encoder: the visibility result mode its draws count with.
    pub(crate) fn occlusion_draw(&mut self) {
        let Some(o) = self.occl.as_mut() else {
            return;
        };
        // (the encoder the draw goes to, whoever opened it; ids differ per encoder within a
        // command buffer, and a flush forgets the last one)
        let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) else {
            o.tracker.blind();
            return;
        };
        if let Some(m) = o.tracker.draw(e.identity(), e.has_visibility_buffer()) {
            e.set_visibility_result_mode(vis_mode(m.mode), m.slot as usize * 8);
        }
    }

    /// Whether the command buffer should be committed before the next encoder opens (slots
    /// running out).
    pub(crate) fn occlusion_wants_commit(&self) -> bool {
        self.occl.as_ref().is_some_and(|o| o.tracker.wants_flush())
    }

    /// Before a render encoder opens: in the per-encoder mode, the sums of what the
    /// previous render encoder counted, in this command buffer (the next pass may reset
    /// the visibility results). Its slots are free again after the sum (ordered by the
    /// tracked visibility buffer).
    pub(crate) fn occlusion_encoder_end(&mut self, op: u16) {
        let Some(o) = self.occl.as_mut() else {
            return;
        };
        if !o.per_encoder || !o.tracker.counted() {
            return;
        }
        let f = o.tracker.flush();
        let vis = o.vis.clone();
        if f.is_empty() {
            return;
        }
        if let Err(e) = self.occlusion_sum(op, &f, vis) {
            self.report(e);
        }
    }

    /// Before the command buffer is committed (its encoders end with it): the sums of the
    /// queries it counted into their cells, in one dispatch.
    pub(crate) fn occlusion_flush(&mut self, op: u16) {
        let Some(o) = self.occl.as_mut() else {
            return;
        };
        let active = o.tracker.active();
        let f = o.tracker.flush();
        o.idle = if active { 0 } else { o.idle.saturating_add(1) };
        // the buffer this command buffer used is free once it completed
        let serial = self.serial + 1;
        let vis = o.vis.take();
        if let Some(v) = &vis {
            if o.spare.len() >= SPARE {
                o.spare.remove(0);
            }
            o.spare.push((serial, v.clone()));
        }
        if f.is_empty() {
            return;
        }
        if let Err(e) = self.occlusion_sum(op, &f, vis) {
            self.report(e);
        }
    }

    fn occlusion_sum(
        &mut self,
        op: u16,
        f: &vmmate_gpucmd::occlusion::Flush,
        vis: Option<Buffer>,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let Some(o) = self.occl.as_mut() else {
            return Ok(());
        };
        if o.sum.is_none() {
            let _pool = vmmate_metal::Pool::new();
            let lib = self.device.compile(SUM).map_err(metal)?;
            o.sum = Some(
                self.device
                    .new_compute_pipeline(&lib.function("vmm_occl_sum").map_err(metal)?)
                    .map_err(metal)?,
            );
        }
        // the visibility buffer the slots were counted in; none: nothing was counted
        // (saturated or empty queries only)
        let vis = match vis {
            Some(v) => v,
            None => match &o.empty {
                Some(b) => b.clone(),
                None => {
                    let b = self.device.new_buffer(8).map_err(metal)?;
                    o.empty = Some(b.clone());
                    b
                }
            },
        };
        let mut entries = Vec::with_capacity(f.entries.len() * 16);
        for e in &f.entries {
            for w in [e.cell, e.first, e.count, e.flags] {
                entries.extend_from_slice(&w.to_le_bytes());
            }
        }
        let mut slots: Vec<u8> = f.slots.iter().flat_map(|s| s.to_le_bytes()).collect();
        if slots.is_empty() {
            slots.extend_from_slice(&[0; 4]);
        }
        // small lists go inline (set_bytes, no allocation); larger ones in a buffer the
        // command buffer retains
        let inline = |b: &[u8]| b.len() <= 4096;
        let es = (!inline(&entries))
            .then(|| self.device.new_buffer_with_bytes(&entries))
            .transpose()
            .map_err(metal)?;
        let sl = (!inline(&slots))
            .then(|| self.device.new_buffer_with_bytes(&slots))
            .transpose()
            .map_err(metal)?;
        let n = f.entries.len() as u32;
        let dims = [
            n,
            f.slots.len() as u32,
            (vis.len() / 8) as u32,
            (o.cells.len() / 8) as u32,
        ];
        let dims: Vec<u8> = dims.iter().flat_map(|d| d.to_le_bytes()).collect();
        let cells = o.cells.clone();
        let Some(sum) = o.sum.take() else {
            return Ok(());
        };
        self.stats.occl_sums += u64::from(n);
        self.note_break(crate::tbdr::BreakCause::Query);
        let e = self.main_buffer().compute();
        e.set_pipeline(&sum);
        let r = (|| {
            e.set_buffer(0, &vis, 0)?;
            match &es {
                Some(b) => e.set_buffer(1, b, 0)?,
                None => e.set_bytes(1, &entries)?,
            }
            match &sl {
                Some(b) => e.set_buffer(2, b, 0)?,
                None => e.set_bytes(2, &slots)?,
            }
            e.set_buffer(3, &cells, 0)?;
            e.set_bytes(4, &dims)?;
            e.dispatch((n.div_ceil(64), 1, 1), (64, 1, 1));
            Ok(())
        })();
        if let Some(o) = self.occl.as_mut() {
            o.sum = Some(sum);
        }
        r.map_err(metal)?;
        self.compute.all_dirty();
        Ok(())
    }

    /// `Occlusion::Copy`: the sums so far, then `count` cells from `first` into `dst`, in
    /// stream order.
    fn occlusion_copy(
        &mut self,
        op: u16,
        first: u32,
        count: u32,
        dst: Dst,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let Some(cells) = self
            .occl
            .as_ref()
            .filter(|o| {
                first
                    .checked_add(count)
                    .is_some_and(|e| e <= o.tracker.cells())
            })
            .map(|o| o.cells.clone())
        else {
            return Err(bad("occlusion copy outside the cell region"));
        };
        let n = count as usize * 8;
        // the sums of ended queries among the copied cells go first (committed with this
        // command buffer, before the blit); other cells are final already (an earlier
        // command buffer summed them, in queue order)
        if self
            .occl
            .as_ref()
            .is_some_and(|o| o.tracker.pending(first, count))
        {
            self.note_break(crate::tbdr::BreakCause::Query);
            self.commit();
        }
        let serial = self.encoding_serial();
        match dst {
            Dst::Buffer { id, offset } => {
                let b = match self.objects.get(&id) {
                    Some(crate::Object::Buffer(b)) => b.clone(),
                    Some(_) => {
                        return Err(ExecError::WrongKind {
                            op,
                            id,
                            expected: "buffer",
                        });
                    }
                    None => return Err(ExecError::UnknownId { op, id }),
                };
                if offset.checked_add(n as u64).is_none_or(|e| e > b.len) {
                    return Err(bad("occlusion copy past the buffer"));
                }
                self.note_break(crate::tbdr::BreakCause::Query);
                self.command_buffer()
                    .blit()
                    .copy_buffer(&cells, first as usize * 8, &b.buffer, offset as usize, n)
                    .map_err(metal)?;
                b.gpu_writes(serial);
            }
            Dst::Memory { addr, len } => {
                if self.foreign_producer {
                    return Err(bad("producer memory is not reachable from the GPU process"));
                }
                // SAFETY: protocol contract (`Dst::Memory`): page-aligned producer memory
                // (decoder) the producer keeps until the next Fence completes; `n <= len`
                // (decoder).
                let d = unsafe {
                    self.device
                        .new_buffer_no_copy(addr as *mut u8, len as usize)
                }
                .map_err(metal)?;
                self.note_break(crate::tbdr::BreakCause::Query);
                self.command_buffer()
                    .blit()
                    .copy_buffer(&cells, first as usize * 8, &d, 0, n)
                    .map_err(metal)?;
            }
        }
        self.stats.occl_copies += 1;
        Ok(())
    }
}
