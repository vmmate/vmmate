//! The immediate context (ID3D11DeviceContext1-4 on the device's recorder): a port of com.rs's
//! Context_Impl over table handles. Each method takes decoded arguments (handles, copied arrays)
//! and the call's [World]; the guest side (stack words, copy_in, outputs) is [super::methods]'s.
//! Bound objects are held in the recorder's [Holds](crate::recorder::Holds) by handle, in
//! [hold]'s layout, as the i686 front holds COM pointers there.

use vmmate_gpucmd::cmd::{self as gc, ShaderStage, limits};

use super::hold::{self, stage_slot};
use super::world::World;
use crate::objects::{Sub, View};
use crate::recorder::{Recorder, Target};
use crate::table::{Handle, Kind};

/// D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL and D3D11_KEEP_UNORDERED_ACCESS_VIEWS.
pub const KEEP: u32 = u32::MAX;

/// A bound output: the viewed resource and what of it the view covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    pub resource: Handle,
    pub sub: Sub,
}

impl Output {
    pub fn of(v: &View) -> Output {
        Output {
            resource: v.resource,
            sub: v.sub,
        }
    }

    /// com.rs's Sub::overlaps.
    pub fn overlaps(&self, o: &Output) -> bool {
        let (a, b) = (&self.sub, &o.sub);
        self.resource == o.resource
            && a.planes & b.planes != 0
            && a.mips.0 < b.mips.1
            && b.mips.0 < a.mips.1
            && a.slices.0 < b.slices.1
            && b.slices.0 < a.slices.1
    }
}

/// The immediate context's own state (what the recorder does not keep).
#[derive(Default)]
pub struct Imm {
    /// What the bound render targets and depth-stencil view write (the SRV hazard rule).
    pub outputs: Vec<Output>,
    /// SetPredication's predicate and value.
    pub predication: (Option<Handle>, bool),
    /// The predicate's result equals its value: draws, dispatches and clears are skipped.
    pub predicated: bool,
    /// SwapDeviceContextState's active ContextState (held by the context); None: the state the
    /// context started with, no object made for it yet.
    pub state_object: Option<Handle>,
}

const STAGES: [ShaderStage; 6] = [
    ShaderStage::Vertex,
    ShaderStage::Pixel,
    ShaderStage::Geometry,
    ShaderStage::Hull,
    ShaderStage::Domain,
    ShaderStage::Compute,
];

/// The handle value a hold slot keeps (0: none).
fn raw(h: Option<Handle>) -> usize {
    h.map_or(0, |h| h.0 as usize)
}

fn held(r: &Recorder, slot: usize) -> Option<Handle> {
    match r.holds.get(slot) {
        0 => None,
        v => Some(Handle(v as u32)),
    }
}

impl Imm {
    /// Records f, then replaces the holds from slot start on with items: an unchanged slot costs
    /// nothing, a changed one holds the new object and gives back the old (com.rs Context_Impl::bind).
    pub fn bind<R>(
        &mut self,
        w: &mut World<'_>,
        start: usize,
        items: impl IntoIterator<Item = Option<Handle>>,
        f: impl FnOnce(&mut Recorder) -> R,
    ) -> R {
        let out = f(w.rec);
        for (i, v) in items.into_iter().enumerate() {
            let at = start + i;
            if at >= hold::COUNT {
                break;
            }
            let v = v.filter(|h| w.objs.kind(*h).is_some());
            if w.rec.holds.get(at) == raw(v) {
                continue;
            }
            if let Some(h) = v {
                w.hold(h);
            }
            let old = w.rec.holds.replace(at, hold::COUNT, raw(v), 0);
            if old != 0 {
                w.release(Handle(old as u32));
            }
        }
        out
    }

    pub fn flush(&mut self, w: &mut World<'_>) {
        w.rec.app_flush();
    }

    pub fn clear_state(&mut self, w: &mut World<'_>) {
        self.outputs.clear();
        self.bind(w, 0, std::iter::repeat_n(None, hold::COUNT), |r| {
            r.clear_state()
        });
        self.set_predicate(w, None, false);
        self.predicated = false;
    }

    /// Replaces the predicate (held) without deciding the skip.
    fn set_predicate(&mut self, w: &mut World<'_>, p: Option<Handle>, value: bool) {
        let p = p.filter(|h| w.hold(*h));
        if let (Some(old), _) = std::mem::replace(&mut self.predication, (p, value)) {
            w.release(old);
        }
    }

    // ---- input assembler

    pub fn ia_set_input_layout(&mut self, w: &mut World<'_>, l: Option<Handle>) {
        let id = w.id(l, Kind::InputLayout);
        self.bind(w, hold::LAYOUT, [l], |r| r.set_input_layout(id));
    }

    pub fn ia_set_vertex_buffers(
        &mut self,
        w: &mut World<'_>,
        start: u32,
        bufs: &[Option<Handle>],
        strides: &[u32],
        offsets: &[u32],
    ) {
        let n = bufs
            .len()
            .min(limits::VERTEX_BUFFERS.saturating_sub(start) as usize);
        let mut vbs = [gc::VertexBuffer::default(); limits::VERTEX_BUFFERS as usize];
        for (i, v) in vbs.iter_mut().enumerate().take(n) {
            *v = gc::VertexBuffer {
                buffer: w.id(bufs[i], Kind::Buffer),
                stride: strides.get(i).copied().unwrap_or(0),
                offset: offsets.get(i).copied().unwrap_or(0),
            };
        }
        self.bind(
            w,
            hold::VB + start as usize,
            bufs[..n].iter().copied(),
            |r| r.set_vertex_buffers(start, &vbs[..n]),
        );
    }

    pub fn ia_set_index_buffer(
        &mut self,
        w: &mut World<'_>,
        b: Option<Handle>,
        format: u32,
        offset: u32,
    ) {
        let id = w.id(b, Kind::Buffer);
        self.bind(w, hold::IB, [b], |r| r.set_index_buffer(id, format, offset));
    }

    pub fn ia_set_primitive_topology(&mut self, w: &mut World<'_>, t: u32) {
        w.rec.set_topology(t);
    }

    // ---- shader stages

    pub fn set_shader(&mut self, w: &mut World<'_>, stage: ShaderStage, s: Option<Handle>) {
        let Some(kind) = shader_kind(stage) else {
            return;
        };
        let id = w.id(s, kind);
        let bound = s.is_some();
        let unexecuted = matches!(
            stage,
            ShaderStage::Geometry | ShaderStage::Hull | ShaderStage::Domain
        );
        self.bind(w, hold::SHADER + stage_slot(stage), [s], |r| {
            r.set_shader(stage, id);
            if unexecuted {
                r.set_unexecuted_stage(stage, bound && id == 0);
            }
        });
    }

    /// *SetConstantBuffers(1): ranges are (first constant, count) per buffer when both arrays are
    /// given.
    pub fn set_constant_buffers(
        &mut self,
        w: &mut World<'_>,
        stage: ShaderStage,
        start: u32,
        bufs: &[Option<Handle>],
        ranges: Option<(&[u32], &[u32])>,
    ) {
        let n = bufs
            .len()
            .min(limits::CONSTANT_BUFFERS.saturating_sub(start) as usize);
        let mut ids = [0u32; limits::CONSTANT_BUFFERS as usize];
        for (id, b) in ids.iter_mut().zip(&bufs[..n]) {
            *id = w.id(*b, Kind::Buffer);
        }
        let base = hold::CB + stage_slot(stage) * limits::CONSTANT_BUFFERS as usize;
        let ranges = ranges.map(|(f, c)| (&f[..n.min(f.len())], &c[..n.min(c.len())]));
        self.bind(
            w,
            base + start as usize,
            bufs[..n].iter().copied(),
            |r| match ranges {
                Some(rg) => r.set_constant_buffer_ranges(stage, start, &ids[..n], Some(rg)),
                None => r.set_constant_buffers(stage, start, &ids[..n]),
            },
        );
    }

    pub fn set_shader_resources(
        &mut self,
        w: &mut World<'_>,
        stage: ShaderStage,
        start: u32,
        views: &[Option<Handle>],
    ) {
        let n = views
            .len()
            .min(limits::SHADER_RESOURCES.saturating_sub(start) as usize);
        let mut given = [None; limits::SHADER_RESOURCES as usize];
        for (g, v) in given.iter_mut().zip(&views[..n]) {
            let hazard = !self.outputs.is_empty()
                && w.view(*v, Kind::Srv)
                    .is_some_and(|s| self.outputs.iter().any(|o| o.overlaps(&Output::of(s))));
            *g = if hazard { None } else { *v };
        }
        let mut ids = [0u32; limits::SHADER_RESOURCES as usize];
        for (id, v) in ids.iter_mut().zip(&given[..n]) {
            *id = w.id(*v, Kind::Srv);
        }
        let base = hold::SRV + stage_slot(stage) * limits::SHADER_RESOURCES as usize;
        self.bind(w, base + start as usize, given[..n].iter().copied(), |r| {
            r.set_shader_resources(stage, start, &ids[..n])
        });
    }

    /// Unbinds the shader resource views (every stage) that read what is now bound for output.
    fn unbind_hazards(&mut self, w: &mut World<'_>) {
        if self.outputs.is_empty() {
            return;
        }
        let lean = crate::recorder::lean_calls();
        let mut hit: Vec<(ShaderStage, u32)> = Vec::new();
        for stage in STAGES {
            let base = hold::SRV + stage_slot(stage) * limits::SHADER_RESOURCES as usize;
            let end = base + limits::SHADER_RESOURCES as usize;
            let slots: Vec<usize> = if lean {
                w.rec.holds.held_in(base, end).collect()
            } else {
                (base..end).collect()
            };
            for at in slots {
                let Some(h) = held(w.rec, at) else { continue };
                if let Some(v) = w.view(Some(h), Kind::Srv)
                    && self.outputs.iter().any(|o| o.overlaps(&Output::of(v)))
                {
                    hit.push((stage, (at - base) as u32));
                }
            }
        }
        for (stage, slot) in hit {
            self.set_shader_resources(w, stage, slot, &[None]);
        }
    }

    pub fn set_samplers(
        &mut self,
        w: &mut World<'_>,
        stage: ShaderStage,
        start: u32,
        s: &[Option<Handle>],
    ) {
        let n = s.len().min(limits::SAMPLERS.saturating_sub(start) as usize);
        let mut ids = [0u32; limits::SAMPLERS as usize];
        for (id, v) in ids.iter_mut().zip(&s[..n]) {
            *id = w.id(*v, Kind::SamplerState);
        }
        let base = hold::SAMPLER + stage_slot(stage) * limits::SAMPLERS as usize;
        self.bind(w, base + start as usize, s[..n].iter().copied(), |r| {
            r.set_samplers(stage, start, &ids[..n])
        });
    }

    // ---- state queries: references from the holds, values from the recorder

    /// The held objects of slots base + start .. base + start + n, cut at limit (the caller's
    /// probe zeroed the app's slots past it: never an app-sized vector).
    pub fn held_range(
        &self,
        w: &World<'_>,
        base: usize,
        limit: u32,
        start: u32,
        n: u32,
    ) -> Vec<Option<Handle>> {
        let live = limit.saturating_sub(start).min(n) as usize;
        (0..live)
            .map(|i| held(w.rec, base + start as usize + i))
            .collect()
    }

    pub fn held_one(&self, w: &World<'_>, slot: usize) -> Option<Handle> {
        held(w.rec, slot)
    }

    // ---- compute and unordered access views

    /// UAV slots the D3D11 entry points take: u0-u15 (a device a Direct3D 12 device executes on
    /// never runs native).
    pub fn uav_slots(&self) -> u32 {
        limits::REGISTER_UAVS
    }

    fn set_uavs(
        &mut self,
        w: &mut World<'_>,
        stage: ShaderStage,
        base: usize,
        start: u32,
        views: &[Option<Handle>],
        counts: Option<&[u32]>,
    ) {
        let n = views
            .len()
            .min(self.uav_slots().saturating_sub(start) as usize);
        let views = &views[..n];
        let mut ids = [0u32; limits::UAVS as usize];
        for (id, v) in ids.iter_mut().zip(views) {
            *id = w.id(*v, Kind::Uav);
        }
        let counts = counts.map(|c| &c[..n.min(c.len())]);
        self.bind(w, base + start as usize, views.iter().copied(), |r| {
            r.set_uavs(stage, start, &ids[..n], counts)
        });
    }

    pub fn cs_set_unordered_access_views(
        &mut self,
        w: &mut World<'_>,
        start: u32,
        views: &[Option<Handle>],
        counts: Option<&[u32]>,
    ) {
        let n = views
            .len()
            .min(self.uav_slots().saturating_sub(start) as usize);
        self.set_uavs(
            w,
            ShaderStage::Compute,
            hold::CS_UAV,
            start,
            &views[..n],
            counts,
        );
    }

    /// OMSetRenderTargetsAndUnorderedAccessViews: render targets as OMSetRenderTargets (unless
    /// KEEP), then the pixel UAV table is replaced by the views from slot start (unless KEEP).
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors OMSetRenderTargetsAndUnorderedAccessViews's parameter list"
    )]
    pub fn om_set_render_targets_and_unordered_access_views(
        &mut self,
        w: &mut World<'_>,
        nrtv: u32,
        rtvs: &[Option<Handle>],
        dsv: Option<Handle>,
        start: u32,
        n: u32,
        uavs: &[Option<Handle>],
        counts: Option<&[u32]>,
    ) {
        if nrtv != KEEP {
            self.om_set_render_targets(w, rtvs, dsv);
        }
        if n == KEEP {
            return;
        }
        let max = self.uav_slots();
        let start = start.min(max);
        let n = n.min(max - start) as usize;
        let given = n.min(uavs.len());
        let mut table = [None; limits::UAVS as usize];
        table[start as usize..start as usize + given].copy_from_slice(&uavs[..given]);
        let mut all = [u32::MAX; limits::UAVS as usize];
        if let Some(c) = counts {
            for i in 0..n.min(c.len()) {
                all[start as usize + i] = c[i];
            }
        }
        self.set_uavs(w, ShaderStage::Pixel, hold::PS_UAV, 0, &table, Some(&all));
    }

    pub fn dispatch(&mut self, w: &mut World<'_>, x: u32, y: u32, z: u32) {
        if self.predicated {
            return;
        }
        w.rec.dispatch(x, y, z);
        log_a8_lines(w.rec.take_a8_lines());
    }

    pub fn dispatch_indirect(&mut self, w: &mut World<'_>, args: Option<Handle>, offset: u32) {
        use crate::indirect::{Kind as IKind, Route, count};
        if self.predicated {
            return;
        }
        let Some(width) = w.buffer(args).map(|b| b.desc.size) else {
            count(IKind::Dispatch, Route::Refused);
            return;
        };
        if crate::indirect::range(offset, crate::indirect::DISPATCH_LEN, width).is_err() {
            count(IKind::Dispatch, Route::Refused);
            return;
        }
        count(IKind::Dispatch, Route::Gpu);
        let id = w.id(args, Kind::Buffer);
        w.rec.dispatch_indirect(id, offset);
        log_a8_lines(w.rec.take_a8_lines());
    }

    /// Draw(Indexed)InstancedIndirect: the GPU reads the arguments (VMMATE_D3D11_GPU_INDIRECT),
    /// else they are read back from the buffer and drawn directly (com.rs indirect_draw_args).
    pub fn draw_indirect(
        &mut self,
        w: &mut World<'_>,
        args: Option<Handle>,
        offset: u32,
        indexed: bool,
    ) {
        use crate::indirect::{Kind as IKind, Route, count};
        if self.predicated {
            return;
        }
        let kind = if indexed {
            IKind::DrawIndexed
        } else {
            IKind::Draw
        };
        let Some(width) = w.buffer(args).map(|b| b.desc.size) else {
            count(kind, Route::Refused);
            return;
        };
        let Ok(range) = crate::indirect::range(offset, kind.args_len(), width) else {
            count(kind, Route::Refused);
            return;
        };
        let id = w.id(args, Kind::Buffer);
        let route = if crate::indirect::gpu_indirect() {
            if !w.rec.stats_queries_open() {
                match w.rec.draw_indirect(id, offset, indexed) {
                    Ok(()) => {
                        count(kind, Route::Gpu);
                        return;
                    }
                    Err(f) => Route::readback(f),
                }
            } else {
                Route::ReadbackStatistics
            }
        } else {
            Route::ReadbackOff
        };
        count(kind, route);
        let mut v = vec![0u8; range.len()];
        match w
            .rec
            .read_indirect_args(id, offset, indexed, crate::indirect::rescue(), &mut v)
        {
            None => {}
            Some(f) => {
                count(kind, Route::failed(f));
                return;
            }
        }
        if indexed {
            if let Some(a) = crate::indirect::DrawIndexed::parse(&v).filter(|a| !a.is_empty()) {
                self.draw_indexed(
                    w,
                    a.indices,
                    a.instances,
                    a.start_index,
                    a.base_vertex,
                    a.start_instance,
                );
            }
        } else if let Some(a) = crate::indirect::Draw::parse(&v).filter(|a| !a.is_empty()) {
            self.draw(w, a.vertices, a.instances, a.start_vertex, a.start_instance);
        }
    }

    pub fn clear_unordered_access_view(
        &mut self,
        w: &mut World<'_>,
        v: Option<Handle>,
        float: bool,
        vals: [u32; 4],
    ) {
        if self.predicated {
            return;
        }
        let view = w.view(v, Kind::Uav);
        let id = view.map_or(0, |u| u.id);
        let a8 = view.is_some_and(stored_a8_texture_view);
        let vals = if a8 {
            if float {
                crate::format::a8_clear(vals.map(f32::from_bits)).map(f32::to_bits)
            } else {
                crate::format::a8_clear(vals)
            }
        } else {
            vals
        };
        w.rec.clear_uav(id, float, vals);
    }

    pub fn copy_structure_count(
        &mut self,
        w: &mut World<'_>,
        dst: Option<Handle>,
        offset: u32,
        v: Option<Handle>,
    ) {
        let (d, view) = (w.id(dst, Kind::Buffer), w.id(v, Kind::Uav));
        w.rec.copy_structure_count(d, offset, view);
        if let Some(b) = dst {
            super::xfer::gpu_wrote_default_buffer(w, b);
        }
    }

    // ---- rasterizer

    pub fn rs_set_viewports(&mut self, w: &mut World<'_>, vps: &[gc::Viewport]) {
        w.rec
            .set_viewports(&vps[..vps.len().min(limits::VIEWPORTS as usize)]);
    }

    pub fn rs_set_scissor_rects(&mut self, w: &mut World<'_>, rects: &[gc::Rect]) {
        w.rec
            .set_scissors(&rects[..rects.len().min(limits::VIEWPORTS as usize)]);
    }

    pub fn rs_set_state(&mut self, w: &mut World<'_>, s: Option<Handle>) {
        let id = w.id(s, Kind::RasterizerState);
        self.bind(w, hold::RAST, [s], |r| r.set_rasterizer_state(id));
    }

    // ---- output merger

    pub fn om_set_render_targets(
        &mut self,
        w: &mut World<'_>,
        views: &[Option<Handle>],
        dsv: Option<Handle>,
    ) {
        let views = &views[..views.len().min(limits::RENDER_TARGETS as usize)];
        let mut targets = [Target::default(); limits::RENDER_TARGETS as usize];
        for (t, v) in targets.iter_mut().zip(views) {
            if let Some(rtv) = w.view(*v, Kind::Rtv) {
                *t = Target {
                    view: rtv.id,
                    format: rtv.view.format,
                    samples: rtv.samples,
                };
            }
        }
        let depth = w.view(dsv, Kind::Dsv).map(|d| Target {
            view: d.id,
            format: d.view.format,
            samples: d.samples,
        });
        w.rec.set_render_targets(&targets[..views.len()], depth);
        let rtvs = (0..limits::RENDER_TARGETS as usize).map(|i| views.get(i).copied().flatten());
        self.bind(w, hold::RTV, rtvs.chain([dsv]), |_| ());
        let mut outputs: Vec<Output> = views
            .iter()
            .filter_map(|v| w.view(*v, Kind::Rtv).map(Output::of))
            .collect();
        if let Some(o) = w
            .view(dsv, Kind::Dsv)
            .map(Output::of)
            .filter(|o| o.sub.planes != 0)
        {
            outputs.push(o);
        }
        self.outputs = outputs;
        self.unbind_hazards(w);
    }

    pub fn om_set_blend_state(
        &mut self,
        w: &mut World<'_>,
        b: Option<Handle>,
        factor: Option<[f32; 4]>,
        mask: u32,
    ) {
        let id = w.id(b, Kind::BlendState);
        let f = factor.unwrap_or([1.0; 4]);
        self.bind(w, hold::BLEND, [b], |r| r.set_blend_state(id, f, mask));
    }

    pub fn om_set_depth_stencil_state(
        &mut self,
        w: &mut World<'_>,
        d: Option<Handle>,
        stencil_ref: u32,
    ) {
        let id = w.id(d, Kind::DepthStencilState);
        self.bind(w, hold::DEPTH, [d], |r| {
            r.set_depth_stencil_state(id, stencil_ref)
        });
    }

    pub fn so_set_targets(
        &mut self,
        w: &mut World<'_>,
        targets: &[Option<Handle>],
        offsets: &[u32],
    ) {
        let n = targets.len().min(4);
        let (mut ids, mut offs, mut sizes) = ([0u32; 4], [0u32; 4], [0u64; 4]);
        for i in 0..n {
            ids[i] = w.id(targets[i], Kind::Buffer);
            sizes[i] = w.buffer(targets[i]).map_or(0, |b| u64::from(b.desc.size));
            offs[i] = offsets.get(i).copied().unwrap_or(0);
        }
        let held: [Option<Handle>; 4] = std::array::from_fn(|i| targets.get(i).copied().flatten());
        self.bind(w, hold::SO, held, |r| r.set_so_targets(ids, offs, sizes));
    }

    // ---- clears and draws

    pub fn clear_render_target_view(&mut self, w: &mut World<'_>, v: Option<Handle>, c: [f32; 4]) {
        if self.predicated {
            return;
        }
        let Some(rtv) = w.view(v, Kind::Rtv) else {
            return;
        };
        let c = if stored_a8_texture_view(rtv) {
            crate::format::a8_clear(c)
        } else {
            c
        };
        let id = rtv.id;
        w.rec.clear_render_target(id, c);
    }

    pub fn clear_depth_stencil_view(
        &mut self,
        w: &mut World<'_>,
        v: Option<Handle>,
        flags: u32,
        depth: f32,
        stencil: u8,
    ) {
        if self.predicated {
            return;
        }
        let id = w.id(v, Kind::Dsv);
        w.rec.clear_depth_stencil(id, flags, depth, stencil);
    }

    pub fn draw(
        &mut self,
        w: &mut World<'_>,
        count: u32,
        instances: u32,
        start: u32,
        start_instance: u32,
    ) {
        if self.predicated {
            return;
        }
        w.rec.draw(count, instances, start, start_instance);
    }

    pub fn draw_indexed(
        &mut self,
        w: &mut World<'_>,
        count: u32,
        instances: u32,
        start: u32,
        base: i32,
        start_instance: u32,
    ) {
        if self.predicated {
            return;
        }
        w.rec
            .draw_indexed(count, instances, start, base, start_instance);
    }

    pub fn draw_auto(&mut self, w: &mut World<'_>) {
        if self.predicated {
            return;
        }
        w.rec.draw_auto();
    }
}

/// The object kind of a D3D11 stage's shaders (None: a D3D12-only stage).
pub fn shader_kind(s: ShaderStage) -> Option<Kind> {
    Some(match s {
        ShaderStage::Vertex => Kind::VertexShader,
        ShaderStage::Pixel => Kind::PixelShader,
        ShaderStage::Geometry => Kind::GeometryShader,
        ShaderStage::Hull => Kind::HullShader,
        ShaderStage::Domain => Kind::DomainShader,
        ShaderStage::Compute => Kind::ComputeShader,
        _ => return None,
    })
}

/// A texture view of A8_UNORM stored as R8 (a buffer view stays A8).
fn stored_a8_texture_view(v: &View) -> bool {
    !matches!(v.view.dim, crate::viewdesc::Dim::Buffer)
        && v.view.format == crate::format::A8_UNORM
        && crate::format::a8_as_r8()
}

fn log_a8_lines(lines: Vec<String>) {
    for l in lines {
        vmmate_gpucmd::diag::line("vmmate-d3d-ndll: ", format_args!("{l}"));
    }
}
