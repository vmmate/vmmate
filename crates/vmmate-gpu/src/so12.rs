//! D3D12 stream output on the D3D11 stream-output path (docs/designs/d3d12-streamout.md section 4.3,
//! protocol `vmmate_gpucmd::cmd::MINOR_SO12`): SOSetTargets with the app's BufferFilledSize words, the
//! snapshot of those words each draw starts from, and SO statistics queries resolved on the GPU. Nothing
//! here reads GPU memory on the CPU.

use crate::bind::{Bindings, Buf, SO_COUNTER_SCRATCH};
use crate::encode::{Enc, MeshStage};
use crate::{ExecError, Executor};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use vmmate_metal::{Buffer, ComputePipeline};

/// Snapshot slots (16 bytes: the four filled-size words of one draw) in [`State::snaps`].
const SNAP_SLOTS: usize = 256;

/// Views are at most 2 GiB: the shader's 32-bit positions, which reservations may push past the
/// size before pulling them back, never wrap.
const MAX_VIEW: u64 = 1 << 31;

const KERNELS: &str = "#include <metal_stdlib>
using namespace metal;
// ResolveQueryData of D3D12 SO statistics queries: query i's begin words (needed, written) at
// src[4i], its end words at src[4i + 2]; D3D12_QUERY_DATA_SO_STATISTICS (written, then needed,
// u64 each) to dst[4i]. n.x queries; n.y != 0: zeros (streams 1-3).
kernel void vmm_so_resolve(device const uint *src [[buffer(0)]], device uint *dst [[buffer(1)]],
                           constant uint2 &n [[buffer(2)]], uint i [[thread_position_in_grid]]) {
    if (i >= n.x) return;
    uint4 q = n.y != 0u ? uint4(0u) : uint4(src[4u * i], src[4u * i + 1u], src[4u * i + 2u], src[4u * i + 3u]);
    dst[4u * i] = q.w - q.y;
    dst[4u * i + 1u] = 0u;
    dst[4u * i + 2u] = q.z - q.x;
    dst[4u * i + 3u] = 0u;
}
";

/// One D3D12 stream-output target (`Ext::SetStreamOutputTargets12`).
pub struct Target12 {
    pub buffer: Arc<Buf>,
    /// The view's first byte in `buffer` (0 when the view is empty).
    pub offset: u64,
    /// The view's bytes inside `buffer` ([`MAX_VIEW`] at most; 0: nothing is written).
    pub size: u32,
    /// The BufferFilledSize word: an app buffer, or a word of the executor's own.
    pub word: Arc<Buf>,
    pub word_offset: u64,
}

/// The executor's D3D12 stream-output resources, built on first use.
#[derive(Default)]
pub(crate) struct State {
    /// Ring of [`SNAP_SLOTS`] snapshots (hazard tracking orders a reused slot's copy after the
    /// draws that read it).
    snaps: Option<Buffer>,
    next: usize,
    resolve: Option<ComputePipeline>,
}

impl Executor {
    /// Ext::SetStreamOutputTargets12: the D3D12 targets, from now on for every stream-output draw
    /// (the origin variants, `SoDraw` bases on the GPU). A target that fails to resolve fails the
    /// command and leaves no target bound.
    pub(crate) fn set_so_targets12(
        &mut self,
        op: u16,
        (buffers, offsets, sizes): ([u32; 4], [u64; 4], [u32; 4]),
        (filled, filled_offsets): ([u32; 4], [u64; 4]),
    ) -> Result<(), ExecError> {
        if self.bind.so12.is_none() {
            self.bind.pipe_dirty = true;
        }
        self.bind.so12 = Some([const { None }; 4]);
        let mut t: [Option<Target12>; 4] = [const { None }; 4];
        for b in 0..4 {
            if buffers[b] == 0 {
                continue;
            }
            let buffer = self.buffer(op, buffers[b])?;
            let room = buffer.len.saturating_sub(offsets[b]);
            let size = u64::from(sizes[b]).min(room).min(MAX_VIEW) as u32;
            let (word, word_offset) = match filled[b] {
                0 => {
                    let w = self
                        .device
                        .new_buffer_with_bytes(&[0u8; 4])
                        .map_err(|msg| ExecError::Metal { op, msg })?;
                    (Arc::new(Buf::new(w, 4, 0)), 0)
                }
                id => (self.buffer(op, id)?, filled_offsets[b]),
            };
            if word_offset.checked_add(4).is_none_or(|end| end > word.len) {
                return Err(ExecError::BadValue {
                    op,
                    what: "stream output filled-size word outside its buffer",
                });
            }
            // written by the GPU in place: never renamed under a binding
            buffer.pinned.store(true, Ordering::Relaxed);
            word.pinned.store(true, Ordering::Relaxed);
            t[b] = Some(Target12 {
                buffer,
                offset: if size == 0 { 0 } else { offsets[b] },
                size,
                word,
                word_offset,
            });
        }
        self.bind.so12 = Some(t);
        Ok(())
    }

    /// Before a D3D12 stream-output draw: the bound targets' filled-size words as they are before
    /// it, copied on the GPU into a fresh snapshot slot (where the draw starts: its invocations
    /// advance the words themselves). The copy ends the open render encoder, as the end of every
    /// stream-output draw does. None: no declared target is bound.
    pub(crate) fn so12_snapshot(&mut self, op: u16) -> Result<Option<(Buffer, usize)>, ExecError> {
        let (Some(so), Some(targets)) = (self.bind.so.as_ref(), self.bind.so12.as_ref()) else {
            return Ok(None);
        };
        let words: Vec<(usize, Arc<Buf>, u64)> = so
            .layout
            .slots()
            .filter_map(|b| {
                let b = b as usize;
                targets[b]
                    .as_ref()
                    .map(|t| (b, t.word.clone(), t.word_offset))
            })
            .collect();
        if words.is_empty() {
            return Ok(None);
        }
        let metal = |msg| ExecError::Metal { op, msg };
        if self.so12.snaps.is_none() {
            self.so12.snaps = Some(self.device.new_buffer(SNAP_SLOTS * 16).map_err(metal)?);
        }
        let Some(snaps) = self.so12.snaps.clone() else {
            return Ok(None);
        };
        let slot = self.so12.next * 16;
        self.so12.next = (self.so12.next + 1) % SNAP_SLOTS;
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Query);
            self.end_encoder();
        }
        let blit = self.command_buffer().blit();
        for (b, w, at) in &words {
            blit.copy_buffer(&w.buffer, *at as usize, &snaps, slot + 4 * b, 4)
                .map_err(metal)?;
        }
        Ok(Some((snaps, slot)))
    }

    /// Ext::StreamOutputQuery: the statistics words to `offset` of `buffer`, in queue order.
    pub(crate) fn so_query(&mut self, op: u16, buffer: u32, offset: u64) -> Result<(), ExecError> {
        let dst = self.buffer(op, buffer)?;
        if offset.checked_add(8).is_none_or(|end| end > dst.len) {
            return Err(ExecError::BadValue {
                op,
                what: "stream output query outside its buffer",
            });
        }
        dst.pinned.store(true, Ordering::Relaxed);
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Query);
            self.end_encoder();
        }
        let serial = self.encoding_serial();
        let stats = self.so_stats.clone();
        self.command_buffer()
            .blit()
            .copy_buffer(&stats, 0, &dst.buffer, offset as usize, 8)
            .map_err(|msg| ExecError::Metal { op, msg })?;
        dst.gpu_writes(serial);
        Ok(())
    }

    /// Ext::ResolveStreamOutputQueries: one kernel thread per query.
    pub(crate) fn resolve_so_queries(
        &mut self,
        op: u16,
        (src, src_offset): (u32, u64),
        count: u32,
        (dst, dst_offset): (u32, u64),
        zero: bool,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let s = self.buffer(op, src)?;
        let d = self.buffer(op, dst)?;
        d.pinned.store(true, Ordering::Relaxed);
        let bytes = u64::from(count) * 16;
        if src_offset.checked_add(bytes).is_none_or(|end| end > s.len) {
            return Err(bad("stream output queries outside their buffer"));
        }
        if dst_offset.checked_add(bytes).is_none_or(|end| end > d.len) {
            return Err(bad("stream output query results outside their buffer"));
        }
        // (threads would read words others write)
        if src == dst && src_offset < dst_offset + bytes && dst_offset < src_offset + bytes {
            return Err(bad("stream output queries resolved over themselves"));
        }
        if self.so12.resolve.is_none() {
            let _pool = vmmate_metal::Pool::new();
            let lib = self.device.compile(KERNELS).map_err(metal)?;
            let f = lib.function("vmm_so_resolve").map_err(metal)?;
            self.so12.resolve = Some(self.device.new_compute_pipeline(&f).map_err(metal)?);
        }
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::Query);
            self.end_encoder();
        }
        let serial = self.encoding_serial();
        self.command_buffer();
        let (Some(cb), Some(p)) = (self.cb.as_mut(), self.so12.resolve.as_ref()) else {
            return Err(ExecError::NoPass { op });
        };
        let e = cb.compute();
        e.set_pipeline(p);
        e.set_buffer(0, &s.buffer, src_offset as usize)
            .map_err(metal)?;
        e.set_buffer(1, &d.buffer, dst_offset as usize)
            .map_err(metal)?;
        let n: Vec<u8> = [count, u32::from(zero)]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        e.set_bytes(2, &n).map_err(metal)?;
        e.dispatch((count.div_ceil(64), 1, 1), (64, 1, 1));
        self.compute.all_dirty();
        d.gpu_writes(serial);
        Ok(())
    }
}

impl Bindings {
    /// [`Bindings::prepare_so`] for D3D12 targets (origin mode, vmmate-dxbc
    /// `gs::translate_so_mesh_origin`): the same choice of fixed placement or append, but every
    /// filled size lives on the GPU. The targets are bound at their views, their words as the
    /// counters and `snap` (the words before the draw) at `SO_ORIGIN_SLOT`; the shader starts
    /// from the snapshot, clamped to each view, so `SoDraw::base` stays 0 and a fixed output's
    /// limit is the CPU's total (the shader takes the smallest room left).
    pub fn prepare_so12(
        &mut self,
        e: &mut dyn Enc,
        op: u16,
        (dummy, stats, snap): (&Buffer, &Buffer, Option<&(Buffer, usize)>),
        (prims, instances): (u32, u32),
        serial: u64,
    ) -> Result<(), ExecError> {
        use vmmate_dxbc::msl::gs::{
            SO_COUNTER_SLOT, SO_DRAW_SLOT, SO_ORIGIN_SLOT, SO_STATS_SLOT, SO_TARGET_SLOT, SoDraw,
        };
        let (Some(so), Some(targets)) = (self.so.clone(), self.so12.as_ref()) else {
            return Err(ExecError::BadValue {
                op,
                what: "D3D12 stream output draw without a stream-output object",
            });
        };
        let mut used = 0u32;
        for b in so.layout.slots() {
            used |= 1 << b;
        }
        let bound = |b: usize| {
            (used & (1 << b) != 0)
                .then(|| targets[b].as_ref())
                .flatten()
        };
        // a declared slot with no buffer, or an empty view, counts as full: nothing is written to
        // any target (the shader skips size-0 slots in its room checks)
        let all_bound = (0..4)
            .all(|b| used & (1 << b) == 0 || targets[b].as_ref().is_some_and(|t| t.size != 0));
        let mut d = SoDraw {
            cull: u32::from(self.scissor_empty),
            ..SoDraw::default()
        };
        for b in 0..4 {
            if let Some(t) = bound(b) {
                d.size[b] = t.size;
            }
        }
        match so.fixed.filter(|_| !self.mesh_cut) {
            Some(fixed) => {
                let total = u64::from(prims)
                    * u64::from(instances)
                    * u64::from(so.instances)
                    * u64::from(fixed);
                d.fixed = fixed.max(1);
                d.limit = if fixed == 0 || !all_bound {
                    0
                } else {
                    total.min(u64::from(u32::MAX)) as u32
                };
            }
            None => {
                let first = (0..4).find(|&b| bound(b).is_some());
                d.lead = first.filter(|_| all_bound).map_or(0, |b| b as u32 + 1);
                d.multi = u32::from((0..4).filter(|&b| bound(b).is_some()).count() > 1);
            }
        }
        for b in 0..4u32 {
            if used & (1 << b) == 0 {
                continue;
            }
            match bound(b as usize) {
                Some(t) => {
                    e.set_mesh_stage_buffer(
                        MeshStage::Mesh,
                        SO_TARGET_SLOT + b,
                        &t.buffer.buffer,
                        t.offset as usize,
                    );
                    e.set_mesh_stage_buffer(
                        MeshStage::Mesh,
                        SO_COUNTER_SLOT + b,
                        &t.word.buffer,
                        t.word_offset as usize,
                    );
                    t.buffer.gpu_writes(serial);
                    t.word.gpu_writes(serial);
                }
                None => {
                    e.set_mesh_stage_buffer(MeshStage::Mesh, SO_TARGET_SLOT + b, dummy, 0);
                    e.set_mesh_stage_buffer(
                        MeshStage::Mesh,
                        SO_COUNTER_SLOT + b,
                        dummy,
                        SO_COUNTER_SCRATCH + 4 * b as usize,
                    );
                }
            }
        }
        match snap {
            Some((s, at)) => e.set_mesh_stage_buffer(MeshStage::Mesh, SO_ORIGIN_SLOT, s, *at),
            None => e.set_mesh_stage_buffer(MeshStage::Mesh, SO_ORIGIN_SLOT, dummy, 0),
        }
        e.set_mesh_stage_bytes(MeshStage::Mesh, SO_DRAW_SLOT, &d.to_bytes());
        e.set_mesh_stage_buffer(MeshStage::Mesh, SO_STATS_SLOT, stats, 0);
        // later draws in this encoder may read what was written (vertex buffers)
        self.ps_wrote = true;
        Ok(())
    }
}
