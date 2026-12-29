//! D3D12 mesh and amplification shaders on Metal mesh pipelines (`Ext::DispatchMesh`,
//! docs/designs/d3d12-mesh.md, block MS1). The mesh shader rides the pipeline state's vertex
//! shader (D2: only `dispatch_mesh` draws with it, every vertex draw with it is dropped and
//! counted as `mesh_misuse`); the amplification shader comes with each command (D3). The
//! pipeline is the ordinary `pipeline::Key` with `vs` the mesh shader and `gs` the
//! amplification shader (D5), built here with no object function when there is no
//! amplification shader (D4). Bindings: the mesh shader's from the vertex table, the
//! amplification shader's from the geometry table, the pixel shader's as for every draw.
//! Heap ranges (compact layouts, SM 6.6 dynamic resources) in a mesh draw and UAVs in the
//! mesh or amplification stage are refused at draw time (D10), and no mesh pipeline is
//! prewarmed. Indirect grids go through a clamp kernel first (D3D's limits and Metal's 2^21
//! groups), hoisted into the batch's prologue as tessellation pre-passes
//! are (design 12.26) or else splitting the pass. The constant depth bias of UNORM depth
//! targets comes as a float at `MESH_ZBIAS_SLOT` of the mesh function (0 for none; L5).

use crate::bind::{self, Cb};
use crate::encode::{Enc, MeshGrid, MeshStage};
use crate::pipeline::{BlendState, COLOR_SLOTS, Inputs, Key, Pipeline, VERTEX_SLOTS};
use crate::shader::{Shader, link_mesh};
use crate::{ExecError, Executor, Object};
use std::sync::{Arc, Once};
use vmmate_gpucmd::cmd::ShaderStage;
use vmmate_metal::{AttachmentBlend, Device, MeshPipelineDesc, PixelFormat};

/// Thread groups a draw's own grid may hold (mtl12 devlog 031, M1 Max): past it Metal draws
/// nothing and reports nothing, so such direct grids are dropped and counted (D6). Splitting
/// them needs a group-ID offset in the translated mesh shader (follow-up).
pub(crate) const MAX_DIRECT_GROUPS: u64 = 1 << 21;

/// Thread groups of a direct grid (saturating: a hostile grid cannot wrap to a small one).
pub(crate) fn grid_groups(g: [u32; 3]) -> u64 {
    g.iter().fold(1u64, |n, &d| n.saturating_mul(u64::from(d)))
}

/// The pipeline key of a mesh draw (D5): the mesh shader as `vs`, the amplification shader
/// as `gs` (`u32::MAX`: none), no input layout, strides, topology, point-size, depth-bias,
/// layered-rendering or tessellation variant. Shader indices are unique per bytecode, so no
/// mesh key equals a vertex-draw key. `targets`: the pass's colour formats, depth format
/// and sample count.
pub(crate) fn key(
    ms: u32,
    amp: Option<u32>,
    ps: Option<u32>,
    (colors, depth, samples): ([u16; COLOR_SLOTS], u16, u32),
    blend: BlendState,
    sample_mask: u32,
) -> Key {
    let bits = 1u32.checked_shl(samples).map_or(u32::MAX, |b| b - 1);
    Key {
        vs: ms,
        ps: ps.unwrap_or(u32::MAX),
        layout: 0,
        strides: [0; VERTEX_SLOTS],
        colors,
        depth,
        blend,
        points: false,
        zbias: false,
        samples: samples as u8,
        layer_class: 0,
        sample_mask: match sample_mask & bits {
            m if m == bits => u32::MAX,
            m => m,
        },
        gs: amp.unwrap_or(u32::MAX),
        gs_topology: 0,
        tess: (u32::MAX, u32::MAX),
    }
}

/// The payload length of a mesh pipeline (`shader::link_mesh`, the only source of it): the
/// mesh shader reads no more than the amplification shader writes, and a mesh shader reading
/// a payload has an amplification shader (D3).
pub(crate) fn link(amp: Option<&Shader>, ms: &Shader) -> Result<u32, String> {
    let m = ms
        .mesh_link
        .as_deref()
        .ok_or("mesh pipeline: not a mesh shader")?;
    let a = match amp {
        Some(a) => Some(
            a.mesh_link
                .as_deref()
                .ok_or("mesh pipeline: not an amplification shader")?,
        ),
        None => None,
    };
    link_mesh(a, m)
}

/// `pipeline::build` for a mesh shader in the vertex shader's place: `i.gs` is the
/// amplification shader. `attachments`: the colour formats and resolved blend states up to
/// the last bound target; `alpha_to_red`, `dual` and `drop_depth` select the pixel function
/// variant, as for every pipeline.
pub(crate) fn build(
    dev: &Device,
    key: &Key,
    i: &Inputs<'_>,
    (colors, blend): (&[Option<PixelFormat>], &[AttachmentBlend]),
    alpha_to_red: u8,
    dual: bool,
    drop_depth: bool,
) -> Result<Arc<Pipeline>, String> {
    let (ms, amp) = (i.vs, i.gs);
    if i.so.is_some() || i.tess.is_some() || i.layout.is_some() {
        return Err("mesh pipeline: vertex-pipeline stages bound".into());
    }
    let payload_bytes = link(amp, ms)?;
    let mesh = ms.function(dev)?;
    let object = amp.map(|a| a.function(dev)).transpose()?;
    // Neither a pixel shader nor a depth attachment: nothing is written, nothing rasterized.
    // A mesh pipeline that rasterizes needs a fragment function: depth-only draws get an
    // empty one (as geometry shader draws).
    let rasterize = i.ps.is_some() || i.depth.is_some();
    let nop;
    let masked;
    let fragment = match (i.ps, key.sample_mask, dual) {
        (None, _, _) if !rasterize => None,
        (None, u32::MAX, _) => {
            nop = crate::shader::build(
                dev,
                "#include <metal_stdlib>\nusing namespace metal;\nfragment void vmm_nop_fragment() {}\n",
                "vmm_nop_fragment",
            )?;
            Some(&nop.1)
        }
        (None, _, _) => return Err("a sample mask without a pixel shader".into()),
        (Some(p), u32::MAX, false) if alpha_to_red == 0 && !drop_depth => Some(p.function(dev)?),
        (Some(p), m, d) => {
            masked = p.masked_function(dev, m, d, alpha_to_red, drop_depth)?;
            Some(&masked.as_ref().as_ref().map_err(Clone::clone)?.1)
        }
    };
    let threads = |s: &Shader| s.threads.iter().product::<u32>();
    let state = dev.new_mesh_pipeline(&MeshPipelineDesc {
        object,
        mesh,
        fragment,
        colors,
        depth: i.depth,
        blend,
        alpha_to_coverage: key.blend.alpha_to_coverage,
        samples: key.samples.into(),
        payload_bytes,
        object_threads: amp.map_or(1, threads),
        mesh_threads: threads(ms),
        rasterize,
    })?;
    Ok(Arc::new(Pipeline {
        state,
        shaders: (ms.bytecode_hash(), i.ps.map_or(0, |p| p.bytecode_hash())),
        base_wanted: None,
        used_slots: 0,
        per_instance: 0,
        need: [0; VERTEX_SLOTS],
        rate: [1; VERTEX_SLOTS],
        mesh: None,
        tess: None,
    }))
}

impl Executor {
    /// D2: a vertex draw, or its pipeline lookup, whose state names a mesh shader as the
    /// vertex shader is dropped, counted and logged once (only DispatchMesh draws mesh
    /// pipelines). True when dropped.
    pub(crate) fn mesh_misuse(&mut self) -> bool {
        if !self
            .bind
            .state
            .as_ref()
            .is_some_and(|s| s.vs.stage == ShaderStage::Mesh)
        {
            return false;
        }
        self.stats.mesh_misuse += 1;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            eprintln!(
                "vmmate-gpu: a vertex draw with a mesh shader as its vertex shader: dropped (mesh_misuse)"
            )
        });
        true
    }

    /// Ext::DispatchMesh: a mesh draw with the state's mesh shader and pixel shader and the
    /// amplification shader `amplification` (0 = none), over the direct `grid` (`buffer` 0)
    /// or the grid the GPU reads at `offset` of `buffer`. Inside a pass, like a draw.
    pub(crate) fn dispatch_mesh(
        &mut self,
        op: u16,
        amplification: u32,
        grid: [u32; 3],
        (buffer, offset): (u32, u32),
    ) -> Result<(), ExecError> {
        if self.pass.is_none() {
            return Err(ExecError::NoPass { op });
        }
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return Ok(());
        }
        let Some(st) = self.bind.state.as_ref() else {
            return Err(ExecError::NoState { op });
        };
        let (ms, ps) = (st.vs.clone(), st.ps.clone());
        if ms.stage != ShaderStage::Mesh {
            return Err(ExecError::BadValue {
                op,
                what: "DispatchMesh without a mesh shader in the pipeline state",
            });
        }
        let amp = match amplification {
            0 => None,
            id => match self.object(op, id)? {
                Object::Shader(s) if s.stage() == ShaderStage::Amplification => Some(s.get()?),
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "amplification shader",
                    });
                }
            },
        };
        let indirect = match buffer {
            0 => match grid_groups(grid) {
                0 => return Ok(()), // D3D: nothing drawn
                n if n > MAX_DIRECT_GROUPS => {
                    self.stats.mesh_dropped += 1;
                    static ONCE: Once = Once::new();
                    ONCE.call_once(|| {
                        eprintln!(
                            "vmmate-gpu: DispatchMesh {grid:?} ({n} thread groups) is past Metal's 2^21 per draw: dropped (mesh_dropped)"
                        )
                    });
                    return Ok(());
                }
                _ => None,
            },
            id => {
                let b = self.buffer(op, id)?;
                if !offset.is_multiple_of(4) || u64::from(offset) + 12 > b.len {
                    return Err(ExecError::OutOfRange {
                        op,
                        what: "indirect mesh arguments",
                        slot: 0,
                    });
                }
                Some((b, offset))
            }
        };
        // D10: mesh and object functions take no heap ranges (VmmHeapArgs) or UAVs yet
        let stages = [Some(&ms), amp.as_ref()];
        if stages.iter().flatten().any(|s| s.heap_args) || ps.as_ref().is_some_and(|p| p.heap_args)
        {
            return Err(ExecError::Unsupported {
                op,
                what: "heap ranges in a mesh shader draw",
            });
        }
        if stages.iter().flatten().any(|s| !s.uavs.is_empty()) {
            return Err(ExecError::Unsupported {
                op,
                what: "UAVs in a mesh or amplification shader",
            });
        }
        if let (Some(pass), Some(st)) = (self.pass.as_ref(), self.bind.state.as_ref())
            && st.sample_mask & pass.sample_bits() == 0
        {
            return Ok(());
        }
        self.lazy_depth_check_draw(op)?;
        loop {
            let (Some(pass), Some(st)) = (self.pass.as_ref(), self.bind.state.as_ref()) else {
                return Err(ExecError::NoState { op });
            };
            // D3D: a SampleMask without any of the pass's samples writes nothing
            if st.sample_mask & pass.sample_bits() == 0 {
                return Ok(());
            }
            let k = key(
                ms.index,
                amp.as_ref().map(|a| a.index),
                ps.as_ref().map(|p| p.index),
                (
                    pass.formats.map(|f| f.map_or(0, |f| f as u16)),
                    pass.depth_format().map_or(0, |f| f as u16),
                    pass.samples,
                ),
                st.blend,
                st.sample_mask,
            );
            let inputs = Inputs {
                vs: &ms,
                ps: ps.as_deref(),
                layout: None,
                colors: &pass.formats,
                depth: pass.depth_format(),
                bound: 0,
                op,
                dynamic_strides: false,
                gs: amp.as_deref(),
                so: None,
                so_origin: false,
                topology: 0,
                tess: None,
            };
            match self.pipelines.get_or_build(&self.device, &k, &inputs) {
                Ok((p, _)) => {
                    self.bind.set_pipeline(p);
                    break;
                }
                Err(ExecError::Pipeline(msg)) => {
                    if !self.handle_over_budget_pipeline_error(msg)? {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        // short constant buffers are padded from their CPU contents: GPU writes must land
        let pending: Vec<Arc<bind::Buf>> = self
            .bind
            .cbs
            .iter()
            .flatten()
            .filter_map(|cb| match cb {
                Cb::Buffer(b, _, _) if b.last_gpu_write_for_read() > self.completed => {
                    Some(b.clone())
                }
                _ => None,
            })
            .collect();
        for b in &pending {
            self.cpu_current(op, b, crate::SyncCause::Draw)?;
        }
        // L3: the indirect grid, clamped into a scratch slot, before the render encoder draws
        let indirect = match &indirect {
            Some((b, off)) => Some(self.clamp_mesh_grid(op, &b.buffer, *off)?),
            None => None,
        };
        // as draws: UAV writes of an earlier draw's pixel shader end the encoder first (and
        // anything ER1 still holds pending: a merged pass clears ps_wrote, not that)
        if self.mesh_split() && self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::UavSplit);
            self.end_encoder_mid_pass();
        }
        if self.encoder_open() && self.empty_pass_outgrown() {
            self.note_break(crate::tbdr::BreakCause::EmptyGrow);
            self.end_encoder();
        }
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return Ok(());
        }
        self.blind_check();
        if self.tbdr.cover_observing()
            && let Some(p) = self.pass.as_mut()
            && p.cover_load_mask != 0
            && !p.first_draw_checked
        {
            p.cover_load_mask = 0;
            p.first_draw_checked = true;
            self.tbdr
                .record_cover_rejected(crate::cover::CoverReject::PipelineStageOrInstanced);
        }
        if !self.encoder_open() {
            self.open_pass();
        }
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return Ok(());
        }
        // If `open_pass` trimmed trailing MRTs under `VMMATE_GPU_MRT_DEGRADE=1`, rebuild the
        // mesh pipeline for the trimmed `pass.formats` before preparing the encoder.
        while self.bind.pipe_dirty {
            let (Some(pass), Some(st)) = (self.pass.as_ref(), self.bind.state.as_ref()) else {
                return Err(ExecError::NoState { op });
            };
            let k = key(
                ms.index,
                amp.as_ref().map(|a| a.index),
                ps.as_ref().map(|p| p.index),
                (
                    pass.formats.map(|f| f.map_or(0, |f| f as u16)),
                    pass.depth_format().map_or(0, |f| f as u16),
                    pass.samples,
                ),
                st.blend,
                st.sample_mask,
            );
            let inputs = Inputs {
                vs: &ms,
                ps: ps.as_deref(),
                layout: None,
                colors: &pass.formats,
                depth: pass.depth_format(),
                bound: 0,
                op,
                dynamic_strides: false,
                gs: amp.as_deref(),
                so: None,
                so_origin: false,
                topology: 0,
                tess: None,
            };
            match self.pipelines.get_or_build(&self.device, &k, &inputs) {
                Ok((p, _)) => {
                    self.bind.set_pipeline(p);
                    if !self.encoder_open() {
                        self.open_pass();
                    }
                    if self.pass.as_ref().is_some_and(|p| p.failed) {
                        return Ok(());
                    }
                }
                Err(ExecError::Pipeline(msg)) => {
                    if !self.handle_over_budget_pipeline_error(msg)? {
                        return Ok(());
                    }
                    // Retry `get_or_build` on the trimmed `pass.formats` before reopening the
                    // pass so `on_metal_success` is only recorded once both PSO and pass succeed.
                }
                Err(e) => return Err(e),
            }
        }
        let serial = self.encoding_serial();
        if self.bind.has_cb_slab() {
            self.cb_slab_read_serial = self.cb_slab_read_serial.max(serial);
        }
        self.bind.serials = (serial, self.completed);
        let e: Option<&mut dyn Enc> = self
            .cb
            .as_mut()
            .and_then(|cb| cb.render_encoder())
            .map(|e| e as &mut dyn Enc);
        let (Some(e), Some(pass)) = (e, self.pass.as_ref()) else {
            return Err(ExecError::NoPass { op });
        };
        let has_depth = pass.depth.is_some();
        // the pixel stage, fixed-function state and pipeline (no vertex buffers: the mesh
        // pipeline reads none)
        let drawn = self.bind.prepare(
            e,
            op,
            (pass.width, pass.height),
            bind::Range::Vertices { start: 0, count: 1 },
            has_depth,
            &self.device,
            (0, 1),
            &self.dummy,
        )?;
        if drawn.is_none() {
            return Ok(()); // scissored away entirely
        }
        self.bind
            .prepare_mesh12(e, op, &self.device, amp.as_deref())?;
        // UNORM depth bias (as the vertex path's `zbias`): the constant part in the mesh
        // function, which always reads the float, the slope-scaled part stays Metal's
        let zbias = self.bind.state.as_ref().and_then(|st| {
            crate::exec::depth_bias(pass, st, self.bind.viewport.as_ref()).map(|b| (st, b))
        });
        if let Some((st, _)) = zbias {
            let mut r = st.raster;
            r.bias[0] = 0.0;
            e.set_raster(&r);
        }
        let b = zbias.map_or(0.0f32, |(_, b)| b);
        e.set_mesh_stage_bytes(
            MeshStage::Mesh,
            vmmate_dxil::msl::MESH_ZBIAS_SLOT,
            &b.to_le_bytes(),
        );
        if let Some(ps) = ps.as_ref().filter(|p| !p.uavs.is_empty()) {
            for &(n, _) in &ps.uavs {
                let u = self.bind.uavs[n as usize].as_ref();
                if let Some((b, _, _)) = u.and_then(|u| u.words.as_ref()) {
                    b.gpu_writes(serial);
                }
                if ps.uav_counters & 1u8.checked_shl(u32::from(n)).unwrap_or(0) != 0
                    && let Some(c) = u.and_then(|u| u.counter.as_ref())
                {
                    c.buf.gpu_writes(serial);
                }
            }
            self.bind.ps_wrote = true;
            self.tess_hoist.wrote = true;
            self.er1.pending.add_opaque();
        }
        // ER1: the mesh draw's reads are not followed one by one
        self.er1.pending.add_opaque_reads();
        let object = amp.as_ref().map_or([1, 1, 1], |a| a.threads);
        let grid = match (indirect, self.kernels.as_ref()) {
            (Some(slot), Some(k)) => MeshGrid::Indirect(k.args(), slot),
            (Some(_), None) => return Err(ExecError::NoState { op }),
            (None, _) => MeshGrid::Direct(grid),
        };
        e.draw_mesh_grid(grid, object, ms.threads);
        self.stats.mesh_draws += 1;
        self.so_marked = true;
        self.stats.draws += 1;
        self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
        Ok(())
    }

    /// L3: the indirect grid at `offset` of `src` through the clamp kernel (D3D's limits and
    /// Metal's 2^21 groups; zeroed grids counted as `mesh_indirect_dropped`). Hoisted into the
    /// batch's prologue when a tessellation pre-pass could be (design 12.26: the batch began
    /// with this pass and no draw of it wrote memory), the render encoder staying open; else
    /// the render encoder ends and the clamp runs on the batch's compute encoder (the draw
    /// reopens the pass). Marks the pass as one that hoists, so its next run starts a batch.
    /// Returns the clamped grid's offset in `Kernels::args`.
    fn clamp_mesh_grid(
        &mut self,
        op: u16,
        src: &vmmate_metal::Buffer,
        offset: u32,
    ) -> Result<usize, ExecError> {
        self.stats.mesh_indirect += 1;
        let serial = self.encoding_serial();
        let hoistable = self.tess_hoistable();
        let k = self.kernels(op)?;
        let hoist = hoistable && k.reserve_hoisted(serial);
        self.tess_hoist.seen = true;
        let e = if hoist {
            let (e, fresh) =
                self.batch
                    .prologue_compute(&self.queue, &mut self.copies, self.cb.as_ref());
            // a new prologue encoder: a new heap epoch for the pre-passes after it, and
            // nothing bound yet; the clamp's slots 0-2 are unbound by a later pre-pass
            // that does not bind them (`tess::Hoist::bound`)
            if fresh {
                self.tess_hoist.prologue_encoders += 1;
                self.tess_hoist.bound = (0, 0);
            }
            self.tess_hoist.bound.0 |= 0b111;
            e
        } else {
            if self.encoder_open() {
                self.note_break(crate::tbdr::BreakCause::Compute);
                self.end_encoder();
            }
            self.stats.mesh_clamp_splits += 1;
            self.command_buffer();
            self.compute.all_dirty();
            let Some(cb) = self.cb.as_mut() else {
                return Err(ExecError::NoPass { op });
            };
            cb.compute()
        };
        let Some(k) = self.kernels.as_mut() else {
            return Err(ExecError::NoState { op });
        };
        let slot = k
            .clamp_mesh(e, src, offset as usize)
            .map_err(|msg| ExecError::Metal { op, msg })?;
        // (the app's compute bindings on the batch's compute encoder are resent)
        if !hoist {
            self.compute.all_dirty();
        }
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::ShaderCache;

    fn sample(name: &str) -> Vec<u8> {
        let p = format!(
            "{}/../vmmate-dxil/tests/corpus/mesh/Samples__Desktop__D3D12MeshShaders__src__{name}.cso",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
    }

    #[test]
    fn direct_grids_past_metals_ceiling_are_dropped() {
        assert_eq!(grid_groups([0, 7, 7]), 0);
        assert_eq!(grid_groups([128, 128, 128]), MAX_DIRECT_GROUPS);
        assert!(grid_groups([129, 128, 128]) > MAX_DIRECT_GROUPS);
        // D3D12's own grid limit (4 Mi groups) is past Metal's
        assert!(grid_groups([65535, 64, 1]) > MAX_DIRECT_GROUPS);
        // saturates instead of wrapping
        assert_eq!(grid_groups([u32::MAX; 3]), u64::MAX);
    }

    #[test]
    fn mesh_keys_name_the_mesh_stages_only() {
        let colors = [80, 0, 0, 0, 0, 0, 0, 0];
        let k = key(
            7,
            Some(9),
            None,
            (colors, 252, 4),
            BlendState::default(),
            0xf,
        );
        assert_eq!((k.vs, k.gs, k.ps), (7, 9, u32::MAX));
        assert_eq!((k.layout, k.strides), (0, [0; VERTEX_SLOTS]));
        assert!(!k.points && !k.zbias);
        assert_eq!((k.layer_class, k.gs_topology), (0, 0));
        assert_eq!(k.tess, (u32::MAX, u32::MAX));
        assert_eq!((k.colors, k.depth, k.samples), (colors, 252, 4));
        // every sample of the pass: no sample-mask variant
        assert_eq!(k.sample_mask, u32::MAX);
        let k = key(
            7,
            None,
            Some(3),
            (colors, 0, 4),
            BlendState::default(),
            0b0101,
        );
        assert_eq!((k.gs, k.ps, k.sample_mask), (u32::MAX, 3, 0b0101));
    }

    /// The DGS D3D12MeshShaders samples through the executor's shader cache (translation
    /// only, no GPU): stages, numthreads, and the payload link the pipelines take.
    #[test]
    fn dgs_mesh_shaders_create_and_link() {
        let mut cache = ShaderCache::default();
        let ms_bytes = sample("MeshletRender__MeshletMS.hlsl.main.ms_6_5");
        let ms = cache
            .get_or_compile(1, ShaderStage::Mesh, &ms_bytes)
            .unwrap();
        assert_eq!(ms.stage, ShaderStage::Mesh);
        assert_eq!(ms.threads, [128, 1, 1]);
        assert_eq!(link(None, &ms), Ok(0));
        let ps = cache
            .get_or_compile(
                2,
                ShaderStage::Pixel,
                &sample("MeshletRender__MeshletPS.hlsl.main.ps_6_0"),
            )
            .unwrap();
        assert!(link(None, &ps).is_err());
        // the stage must match the bytecode
        assert!(
            cache
                .get_or_compile(3, ShaderStage::Vertex, &ms_bytes)
                .is_err()
        );
        let a = cache
            .get_or_compile(
                4,
                ShaderStage::Amplification,
                &sample("MeshletCull__MeshletAS.hlsl.main.as_6_5"),
            )
            .unwrap();
        let m = cache
            .get_or_compile(
                5,
                ShaderStage::Mesh,
                &sample("MeshletCull__MeshletMS.hlsl.main.ms_6_5"),
            )
            .unwrap();
        assert_eq!(a.stage, ShaderStage::Amplification);
        assert!(link(Some(&a), &m).unwrap() > 0);
        // a payload-reading mesh shader needs its amplification shader
        assert!(link(None, &m).is_err());
        // and the amplification slot takes only an amplification shader
        assert!(link(Some(&ms), &m).is_err());
    }
}
