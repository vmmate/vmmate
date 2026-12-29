//! Per-command execution (the big match), state resolution and the draw path.

use crate::a8border;
use crate::bind::{self, Cb, State};
use crate::encode::{Enc, Indexed};
use crate::formats;
use crate::passes::{ClearValue, HeldClear, fold_color, fold_depth};
use crate::pipeline::{self, BlendState, COLOR_SLOTS, Element, InputLayout, Inputs};
use crate::shader::Shader;
use crate::{
    ExecError, Executor, MAX_BUFFER_BYTES, MAX_HEAP_BYTES, MAX_TEXTURE_DIM, Object,
    POOLED_CREATE_MAX, Pass,
};
use std::sync::Arc;
use vmmate_gpucmd::cmd::{Box3, LoadAction, PipelineState, ShaderStage, ViewKind};
use vmmate_gpucmd::{Cmd, Data};
use vmmate_metal::{
    Aspect, ColorTarget, DepthTarget, Layers, Load, PixelFormat, RenderPass, StorageMode, TexBox,
    Texture, TextureDesc, TextureType, TextureUsage, image_len, max_levels,
};

pub(crate) mod indirect;
pub(crate) mod roots;

/// What a Create*Texture command asks for (D3D values; `ty` without multisampling).
/// A pipeline state's objects, its shaders as created (`Executor::resolve_objects`).
pub(crate) struct StateObjects {
    pub(crate) vs: crate::shader::Created,
    pub(crate) ps: Option<crate::shader::Created>,
    pub(crate) layout: Option<Arc<InputLayout>>,
    pub(crate) blend: BlendState,
    pub(crate) raster: formats::Raster,
    depth_stencil: Arc<vmmate_metal::DepthStencilState>,
    pub(crate) primitive: vmmate_metal::Primitive,
}

pub(crate) struct NewTexture {
    pub ty: TextureType,
    pub format: u32,
    pub bind_flags: u32,
    pub size: (u32, u32, u32),
    pub mip_levels: u32,
    pub slices: u32,
    pub samples: u32,
    /// D3D11_USAGE_DYNAMIC or D3D11_CPU_ACCESS_WRITE (D3D9: D3DUSAGE_DYNAMIC): the CPU rewrites
    /// it, so it is created without GPU-optimised contents (`TextureDesc::cpu_optimized`).
    pub cpu_written: bool,
    /// Non-DEFAULT D3D11 usage or non-zero CPU access flags (excluded from clear elision).
    pub non_default_usage: bool,
}

/// D3D11_USAGE_DYNAMIC, D3D11_CPU_ACCESS_WRITE.
const USAGE_DYNAMIC: u32 = 2;
const CPU_ACCESS_WRITE: u32 = 0x10000;
/// D3D11_BIND_RENDER_TARGET, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_UNORDERED_ACCESS.
const GPU_WRITTEN_BINDS: u32 = 0x20 | 0x40 | 0x80;
/// Realigned 16-bit index ranges up to this size are copied per draw into the upload ring
/// (`ring::enabled`); larger ones keep the shifted copy of the whole buffer, built once per
/// binding and version.
const REALIGN_RING_MAX: usize = 256 << 10;

#[derive(Clone, Copy)]
enum RawClear {
    Color([f32; 4]),
    DepthStencil(Option<f32>, Option<u8>),
}

impl RawClear {
    fn into_exact(self, has_stencil: bool) -> Option<vmmate_gpucmd::clearelide::ClearVal> {
        match self {
            RawClear::Color(rgba) => vmmate_gpucmd::clearelide::ClearVal::color(rgba),
            RawClear::DepthStencil(d, s) => {
                vmmate_gpucmd::clearelide::ClearVal::depth_stencil(d, s, has_stencil)
            }
        }
    }
}

/// Whether a texture of this D3D11 usage and CPU access is rewritten by the CPU.
pub(crate) fn cpu_written(usage: u32, cpu_access: u32) -> bool {
    usage == USAGE_DYNAMIC || cpu_access & CPU_ACCESS_WRITE != 0
}

/// D3D11CalcSubresource inverse: (mip, slice) of `subresource`, checked.
pub(crate) fn subresource_of(op: u16, t: &Texture, sub: u32) -> Result<(u32, u32), ExecError> {
    let (level, slice) = (sub % t.levels(), sub / t.levels());
    if slice >= t.slices() {
        return Err(ExecError::BadValue {
            op,
            what: "texture subresource",
        });
    }
    Ok((level, slice))
}

/// A D3D11_BOX (None = the whole level) as an origin + size, checked non-empty (the
/// bounds are checked against the texture where it is used).
pub(crate) fn tex_box(
    op: u16,
    t: &Texture,
    level: u32,
    b: Option<Box3>,
) -> Result<TexBox, ExecError> {
    let Some(x) = b else {
        return Ok(((0, 0, 0), t.level_extent(level)));
    };
    if x.right <= x.left || x.bottom <= x.top || x.back <= x.front {
        return Err(ExecError::BadValue {
            op,
            what: "empty or inverted box",
        });
    }
    Ok((
        (x.left, x.top, x.front),
        (x.right - x.left, x.bottom - x.top, x.back - x.front),
    ))
}

fn stage_index(op: u16, stage: ShaderStage) -> Result<usize, ExecError> {
    match stage {
        ShaderStage::Vertex => Ok(0),
        ShaderStage::Pixel => Ok(1),
        ShaderStage::Geometry => Ok(bind::GS_STAGE),
        ShaderStage::Hull => Ok(bind::HS_STAGE),
        ShaderStage::Domain => Ok(bind::DS_STAGE),
        // D3D12 mesh pipelines: bound through the vertex and geometry tables (`mesh12`)
        ShaderStage::Mesh => Ok(0),
        ShaderStage::Amplification => Ok(bind::GS_STAGE),
        _ => Err(ExecError::Unsupported {
            op,
            what: "shader stages other than vertex, pixel, geometry and compute",
        }),
    }
}

/// The binding table of a per-stage binding: Some(0 / 1) for vertex / pixel, None for
/// compute (protocol 1.3: `compute::ComputeState`).
fn binding_stage(op: u16, stage: ShaderStage) -> Result<Option<usize>, ExecError> {
    match stage {
        ShaderStage::Compute => Ok(None),
        s => stage_index(op, s).map(Some),
    }
}

impl Executor {
    pub(crate) fn object(&self, op: u16, id: u32) -> Result<&Object, ExecError> {
        self.objects.get(&id).ok_or(ExecError::UnknownId { op, id })
    }

    /// Records that the batch references view `id`'s texture (`passes`).
    fn touch_view(&mut self, id: u32) {
        if self.passopt.hoist
            && let Some(Object::View(v)) = self.objects.get(&id)
        {
            self.batch.touch(&v.parent);
        }
    }

    /// The blit encoder an upload into `t` (a parent texture) goes to: the batch's
    /// prologue when a render encoder is open and nothing in the batch references `t`
    /// (the encoder stays open, `passes`), else the batch (ending the open encoder).
    /// Placed textures alias other resources of their heap: without ER2 they never hoist (a
    /// hoisted upload could run before, and be overwritten by, earlier work on an alias);
    /// with ER2 the batch compares heap bytes and the descriptor heaps its draws read
    /// (`hazard`, `Executor::upload_hoistable`).
    fn upload_blit(&mut self, t: &Texture) -> &mut vmmate_metal::BlitEncoder {
        let hoistable = self.upload_hoistable(t);
        if hoistable && self.encoder_open() && self.lanes_hoist_ok() {
            self.stats.hoisted_uploads += 1;
            return self
                .batch
                .prologue_blit(&self.queue, &mut self.copies, self.cb.as_ref());
        }
        self.batch.touch(t);
        self.note_break(crate::tbdr::BreakCause::UploadBlit);
        self.command_buffer_tracked().blit()
    }

    /// Parent-relative subresource range covered by an RTV or DSV (handles 3D depth planes
    /// vs 2D-array slices asymmetrically, matching `views.rs:199-218,305-315`).
    fn view_subresource_range(v: &crate::View) -> vmmate_gpucmd::clearelide::SubresourceRange {
        let (mip_start, mip_count) = match &v.spec {
            Some(s) => (s.levels.start, s.levels.end.saturating_sub(s.levels.start)),
            None => (0, v.parent.levels()),
        };
        if v.parent.texture_type() == TextureType::D3 {
            vmmate_gpucmd::clearelide::SubresourceRange {
                mip_start,
                mip_count,
                slice_start: 0,
                slice_count: 1,
                depth_start: v.layers.first,
                depth_count: v.layers.count,
            }
        } else {
            let (slice_start, slice_count) = match &v.spec {
                Some(s) => (s.slices.start, s.slices.end.saturating_sub(s.slices.start)),
                None => (0, v.parent.slices()),
            };
            vmmate_gpucmd::clearelide::SubresourceRange {
                mip_start,
                mip_count,
                slice_start,
                slice_count,
                depth_start: 0,
                depth_count: 1,
            }
        }
    }

    fn clear_elide_eligible(&self, parent: &Arc<Texture>, resource: u32) -> bool {
        let pid = crate::tbdr::spec_id(parent);
        !parent.memoryless()
            && !parent.cpu_optimized()
            && !parent.is_placed()
            && !parent.is_sparse()
            && !parent.purged()
            && parent.buffer_source().is_none()
            && !self.surface_uses.contains_key(&resource)
            && !self.n12_active()
            && !self.lane1_active()
            && !crate::shared::SHARED.holds(parent)
            && !self.tbdr.spec.transient(pid)
            && !self
                .tbdr
                .held_discards
                .iter()
                .any(|d| Arc::ptr_eq(&d.parent, parent))
    }

    /// ClearRenderTargetView / ClearDepthStencilView of view `id`: held for the next pass
    /// (`passes`) or encoded now.
    fn clear_view(
        &mut self,
        op: u16,
        id: u32,
        kind: ViewKind,
        mut what: ClearValue,
        raw_exact: RawClear,
    ) -> Result<(), ExecError> {
        let (view, layers) = self.target(op, id, kind)?;
        let Some(Object::View(v)) = self.objects.get(&id) else {
            return Err(ExecError::UnknownId { op, id });
        };
        let parent = v.parent.clone();
        // Under `VMMATE_GPU_LAZY_DEPTH=1`, track stencil clears on un-upgraded `Depth32Float`
        // textures before `clear_elide` runs (so an elided depth clear never drops a changed
        // stencil value). A stencil-only clear needs no GPU encoder at all.
        if !self.tbdr.lazy_depth.is_empty()
            && kind == ViewKind::DepthStencil
            && let ClearValue::DepthStencil(d_clear, Some(s_clear)) = what
        {
            let pid = crate::tbdr::spec_id(&parent);
            if self.tbdr.lazy_depth.is_lazy(pid) {
                let range = Self::view_subresource_range(v);
                self.tbdr.lazy_depth.note_stencil_clear(
                    pid,
                    range.mip_start,
                    range.mip_count,
                    range.slice_start,
                    range.slice_count,
                    s_clear as u8,
                );
                if d_clear.is_none() {
                    self.tbdr.lazy_depth.note_stencil_clear_elided();
                    return Ok(());
                }
                what = ClearValue::DepthStencil(d_clear, None);
            }
        }
        let elide = if self.tbdr.clear_elide.enabled() {
            let range = Self::view_subresource_range(v);
            let format = v.texture.format() as u32;
            let resource = v.resource;
            let has_stencil = v.texture.format().has_stencil();
            let exact = raw_exact.into_exact(has_stencil);
            let eligible = self.clear_elide_eligible(&parent, resource);
            let pid = self.tbdr.clear_elide_prepare(&parent);
            match exact {
                Some(val) if eligible && !self.tbdr.clear_elide.is_pinned(pid) => {
                    if self.tbdr.clear_elide.is_redundant(pid, range, format, val) {
                        self.tbdr
                            .held_discards
                            .retain(|d| !Arc::ptr_eq(&d.parent, &parent));
                        self.stats.elided_clears += 1;
                        self.tbdr.note_elided_clear();
                        return Ok(());
                    }
                    self.tbdr.clear_elide.on_clear_not_elided(pid, range, val);
                    Some(crate::passes::ClearInfo {
                        range,
                        format,
                        val,
                        epoch: self.tbdr.clear_elide.epoch(),
                    })
                }
                _ => {
                    self.tbdr.clear_elide.invalidate_parent(pid);
                    None
                }
            }
        } else {
            None
        };
        let held = HeldClear {
            view,
            parent: parent.clone(),
            layers,
            what,
            elide,
        };
        // A clear after a discard defines the contents again; one of an attachment of the
        // lingering encoder makes its store pointless (`tbdr`).
        self.note_bound_texture(&parent);
        self.tbdr
            .held_discards
            .retain(|d| !Arc::ptr_eq(&d.parent, &parent));
        let aspects = match what {
            ClearValue::Color(_) => (true, false, false),
            ClearValue::DepthStencil(d, st) => (
                false,
                d.is_some(),
                st.is_some() || !held.view.format().has_stencil(),
            ),
        };
        self.kill_lingering(crate::tbdr::Kill::View(&held.view, layers), aspects);
        self.spec_cleared(&parent, &held.view, layers, aspects);
        if self.passopt.fold {
            if self.pass.is_some() {
                let can_hold_mid_pass = self.persist_pass
                    && self.tbdr.on()
                    && !self.dumping()
                    && !self.pass_attaches(&parent)
                    && !parent.is_placed()
                    && !parent.is_sparse();
                if !can_hold_mid_pass {
                    self.tbdr.clears_pinned = true;
                }
            }
            self.held_clears.push(held);
        } else {
            self.encode_clear(&held);
        }
        Ok(())
    }

    /// Under `VMMATE_TBDR_ASPECT=1`, notifies TB2 for any partial DepthStencil clear in `clears`
    /// while any lingering encoder can still revive its predicted store (F3).
    fn notify_partial_ds_clears(&mut self, clears: &[HeldClear]) {
        if self.tbdr.spec.mode.observes() && self.tbdr.spec.aspect_aware() && !self.n12_active() {
            for c in clears {
                if let ClearValue::DepthStencil(d, st) = c.what {
                    let mask = crate::tbdr::partial_ds_clear_read_mask(
                        c.view.format(),
                        d.is_some(),
                        st.is_some(),
                    );
                    if mask != 0 && self.tbdr.spec.tracked(crate::tbdr::spec_id(&c.parent)) {
                        self.spec_read_texture(&c.parent, mask, false, 0);
                    }
                }
            }
        }
    }

    /// A pass of its own that only clears (every layer of the view); a pass in progress
    /// resumes with Load at its next draw.
    pub(crate) fn encode_clear(&mut self, c: &HeldClear) {
        self.notify_partial_ds_clears(std::slice::from_ref(c));
        self.encode_clears_with(std::slice::from_ref(c), crate::tbdr::FlushClass::Other);
    }

    /// One render encoder that clears every view of `group` (distinct textures, one size,
    /// sample count and layer count, at most one depth/stencil view and
    /// [`COLOR_SLOTS`] colour views: see [`passes::clear_group_len`]).
    fn encode_clears_with(&mut self, group: &[HeldClear], class: crate::tbdr::FlushClass) {
        self.note_clear_break(class);
        // Flushing or encoding a clear while a render pass is open splits that encoder
        // mid-pass: revive TB2 predicted DontCare stores before ending it so the pass can
        // safely reopen with Load at its next draw.
        if self.pass.is_some() && self.encoder_open() {
            self.end_encoder_mid_pass();
        }
        let mut colors: [Option<ColorTarget<'_>>; COLOR_SLOTS] = Default::default();
        let mut count = 0;
        let mut depth = None;
        for c in group {
            self.batch.touch(&c.parent);
            match c.what {
                ClearValue::Color(rgba) => {
                    colors[count] = Some(ColorTarget {
                        texture: &c.view,
                        load: Load::Clear(rgba),
                        layers: c.layers,
                    });
                    count += 1;
                }
                ClearValue::DepthStencil(d, st) => {
                    depth = Some(DepthTarget {
                        texture: &c.view,
                        depth: d.map_or(Load::Load, Load::Clear),
                        stencil: st.map_or(Load::Load, Load::Clear),
                        layers: c.layers,
                    });
                }
            }
        }
        let pass = RenderPass {
            colors: &colors[..count],
            depth,
            empty_size: None,
        };
        self.linger = false;
        match self.command_buffer_tracked().try_render_pass(&pass) {
            Ok(_) => {
                self.stats.clears += 1;
                {
                    let views: Vec<(&Texture, Layers)> =
                        group.iter().map(|c| (&*c.view, c.layers)).collect();
                    self.tbdr.clear_encoder(&views);
                }
                if self.tbdr.pg_on() {
                    use vmmate_gpucmd::passgraph::{Att, DEPTH_SLOT, LoadKind, STENCIL_SLOT};
                    let mut atts = Vec::with_capacity(group.len() + 1);
                    let mut slot = 0u8;
                    for c in group {
                        let bytes = crate::tbdr::att_bytes(
                            &c.view,
                            (c.view.width(), c.view.height()),
                            c.layers,
                        );
                        let a = |slot, load, bytes| Att {
                            parent: crate::tbdr::spec_id(&c.parent),
                            view: Arc::as_ptr(&c.view) as usize as u64,
                            slot,
                            load,
                            bytes,
                        };
                        let load = |set: bool| if set { LoadKind::Clear } else { LoadKind::Load };
                        match c.what {
                            ClearValue::Color(_) => {
                                atts.push(a(slot, LoadKind::Clear, bytes));
                                slot += 1;
                            }
                            ClearValue::DepthStencil(d, st) => {
                                let (dbytes, sbytes) = crate::tbdr::ds_aspect_bytes(
                                    c.view.format(),
                                    (c.view.width(), c.view.height()),
                                    c.view.samples(),
                                    c.layers,
                                );
                                atts.push(a(DEPTH_SLOT, load(d.is_some()), dbytes));
                                if sbytes > 0 {
                                    atts.push(a(STENCIL_SLOT, load(st.is_some()), sbytes));
                                }
                            }
                        }
                    }
                    self.tbdr.pg_clear(&atts);
                }
                self.stats.render_encoders += 1;
                self.stats.grouped_clears += (group.len() - 1) as u64;
                self.bind.encoder_changed();
                self.end_encoder();
                self.record_executed_clear_group(group);
            }
            Err(err) => {
                self.end_encoder();
                self.tbdr.other_encoder();
                // Reactive split on Metal rejection of a multi-attachment clear group: keeps the
                // happy path byte-identical while splitting over-budget clear groups losslessly.
                if group.len() > 1 {
                    let n = crate::passes::clear_group_split_len(group, self.tile_limits);
                    self.encode_clears_with(&group[..n], class);
                    self.encode_clears_with(&group[n..], class);
                    return;
                }
                self.tbdr.note_tile_rejected();
                if self.tbdr.clear_elide.enabled() {
                    self.tbdr.clear_elide.bump_epoch();
                }
                static CLEAR_FAIL_LOGS: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CLEAR_FAIL_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                    eprintln!("vmmate-gpu: clear-only render pass failed ({err})");
                }
                self.report(ExecError::Metal {
                    op: vmmate_gpucmd::cmd::op::CLEAR_RTV,
                    msg: err.to_string(),
                });
            }
        }
    }

    /// Marks every eligible clear in `group` clean after its clear-only encoder executed
    /// (non-deferred `MTLStoreActionStore`, 0 draws), and invalidates any ineligible or
    /// stale-epoch clear so an intervening unrecordable clear (e.g. NaN) cannot leave an
    /// older clean record intact.
    fn record_executed_clear_group(&mut self, group: &[HeldClear]) {
        if !self.tbdr.clear_elide.enabled() {
            return;
        }
        if self.n12_active() || self.lane1_active() {
            self.tbdr.clear_elide.bump_epoch();
            return;
        }
        let cur_epoch = self.tbdr.clear_elide.epoch();
        for c in group {
            let pid = crate::tbdr::spec_id(&c.parent);
            let ok = c.elide.filter(|info| {
                info.epoch == cur_epoch
                    && !c.parent.purged()
                    && !self.tbdr.spec.transient(pid)
                    && !crate::shared::SHARED.holds(&c.parent)
                    && !self
                        .tbdr
                        .held_discards
                        .iter()
                        .any(|d| Arc::ptr_eq(&d.parent, &c.parent))
            });
            if let Some(info) = ok {
                let pid = self.tbdr.clear_elide_prepare(&c.parent);
                self.tbdr.clear_elide.record_executed_clear_at(
                    info.epoch,
                    pid,
                    info.range,
                    info.format,
                    info.val,
                );
                self.tbdr.clear_elide_track(&c.parent);
            } else {
                self.tbdr.clear_elide.invalidate_parent(pid);
            }
        }
    }

    /// Encodes every held clear, in order; consecutive clears of distinct textures that
    /// fit one render pass share its encoder.
    pub(crate) fn flush_clears(&mut self) {
        self.flush_clears_with(crate::tbdr::FlushClass::Other);
    }

    pub(crate) fn flush_clears_with(&mut self, class: crate::tbdr::FlushClass) {
        let held = std::mem::take(&mut self.held_clears);
        // Notify TB2 once across the entire held batch before the first split clear-only encoder
        // closes any lingering render pass (so uncleared aspects still revive lingering stores).
        self.notify_partial_ds_clears(&held);
        let mut rest = &held[..];
        while !rest.is_empty() {
            if self.tbdr.clear_elide.enabled() {
                let first = &rest[0];
                let pid = crate::tbdr::spec_id(&first.parent);
                if let Some(info) = first.elide
                    && info.epoch == self.tbdr.clear_elide.epoch()
                    && !first.parent.purged()
                    && !self.tbdr.spec.transient(pid)
                    && !self
                        .tbdr
                        .held_discards
                        .iter()
                        .any(|d| Arc::ptr_eq(&d.parent, &first.parent))
                    && self
                        .tbdr
                        .clear_elide
                        .is_redundant(pid, info.range, info.format, info.val)
                {
                    self.stats.elided_clears += 1;
                    self.tbdr.note_elided_clear();
                    rest = &rest[1..];
                    continue;
                }
            }
            let n = crate::passes::clear_group_len(rest);
            self.encode_clears_with(&rest[..n], class);
            rest = &rest[n..];
        }
    }

    /// Turns held clears of `pass`'s attachments into its load actions (removing them):
    /// only clears of a whole attachment as the pass attaches it (same view and layers,
    /// and the pass covers it), whose texture no other held clear touches through
    /// another view (their order would change), and whose aspects the pass loads (a pass
    /// that clears the attachment itself supersedes them).
    fn fold_clears(&mut self, pass: &mut Pass) {
        let (pw, ph) = (pass.width, pass.height);
        let whole = |t: &Texture| (t.width(), t.height()) == (pw, ph);
        // Colour slots (bit 8: depth, 9: stencil) whose Clear came from a held clear:
        // a later held clear of the same view replaces its value.
        let mut folded = 0u32;
        let held = std::mem::take(&mut self.held_clears);
        for (i, c) in held.iter().enumerate() {
            let alone = held.iter().enumerate().all(|(j, o)| {
                j == i
                    || !Arc::ptr_eq(&o.parent, &c.parent)
                    || (Arc::ptr_eq(&o.view, &c.view) && o.layers == c.layers)
            });
            let ok = alone
                && whole(&c.view)
                && match c.what {
                    ClearValue::Color(rgba) => fold_color(pass, c, rgba, &mut folded),
                    ClearValue::DepthStencil(depth, stencil) => {
                        fold_depth(pass, c, (depth, stencil), &mut folded)
                    }
                };
            if ok {
                self.stats.folded_clears += 1;
            } else {
                self.held_clears.push(HeldClear {
                    view: c.view.clone(),
                    parent: c.parent.clone(),
                    layers: c.layers,
                    what: c.what,
                    elide: c.elide,
                });
            }
        }
    }

    /// Checks that `id` can name a new object.
    pub(crate) fn fresh(&self, op: u16, id: u32) -> Result<(), ExecError> {
        if id == 0 {
            return Err(ExecError::BadValue {
                op,
                what: "object id 0",
            });
        }
        if self.objects.contains_key(&id) {
            return Err(ExecError::DuplicateId { op, id });
        }
        Ok(())
    }

    pub(crate) fn buffer(&self, op: u16, id: u32) -> Result<Arc<bind::Buf>, ExecError> {
        match self.object(op, id)? {
            Object::Buffer(b) => Ok(b.clone()),
            _ => Err(ExecError::WrongKind {
                op,
                id,
                expected: "buffer",
            }),
        }
    }

    fn view_with_parent(
        &self,
        op: u16,
        id: u32,
        kind: ViewKind,
    ) -> Result<(Arc<Texture>, Arc<Texture>), ExecError> {
        let expected = match kind {
            ViewKind::RenderTarget => "render target view",
            ViewKind::DepthStencil => "depth stencil view",
            ViewKind::ShaderResource => "shader resource view",
        };
        match self.object(op, id)? {
            Object::View(v) if v.kind == kind => Ok((v.texture.clone(), v.parent.clone())),
            _ => Err(ExecError::WrongKind { op, id, expected }),
        }
    }

    /// A draw into the bound targets for the frame's depth pick: direct, indirect
    /// (one per command, whatever count the GPU reads), mesh and stream-output draws. Indirect
    /// calls (`IndirectCall`, ExecuteIndirect) and indirect counts are not counted: a frame
    /// drawn only through them keeps the flat depth.
    pub(crate) fn fg_count_draw(&mut self) {
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return;
        }
        if let Some(p) = self.fg_depth.as_mut() {
            p.draw();
        }
    }

    /// A render target or depth stencil view: its texture and the layers it renders to.
    pub(crate) fn target(
        &self,
        op: u16,
        id: u32,
        kind: ViewKind,
    ) -> Result<(Arc<Texture>, Layers), ExecError> {
        match self.object(op, id)? {
            Object::View(v) if v.kind == kind => Ok((v.texture.clone(), v.layers)),
            _ => Err(ExecError::WrongKind {
                op,
                id,
                expected: match kind {
                    ViewKind::DepthStencil => "depth stencil view",
                    _ => "render target view",
                },
            }),
        }
    }

    fn shader(&self, op: u16, id: u32, stage: ShaderStage) -> Result<Arc<Shader>, ExecError> {
        let expected = match stage {
            ShaderStage::Vertex => "vertex shader",
            ShaderStage::Geometry => "geometry shader",
            _ => "pixel shader",
        };
        match self.object(op, id)? {
            Object::Shader(c) if c.stage() == stage => c.get(),
            _ => Err(ExecError::WrongKind { op, id, expected }),
        }
    }

    fn resolve_state(&self, op: u16, s: &PipelineState) -> Result<State, ExecError> {
        let o = self.resolve_objects(op, s)?;
        Ok(State {
            vs: o.vs.get()?,
            ps: o.ps.map(|c| c.get()).transpose()?,
            topology: s.topology,
            layout: o.layout,
            blend: o.blend,
            raster: o.raster,
            depth_stencil: o.depth_stencil,
            primitive: o.primitive,
            sample_mask: s.sample_mask,
        })
    }

    /// The objects `s` names, its shaders as created (never waits for a translation).
    pub(crate) fn resolve_objects(
        &self,
        op: u16,
        s: &PipelineState,
    ) -> Result<StateObjects, ExecError> {
        // a mesh shader there: a D3D12 mesh pipeline's state (`mesh12`; only DispatchMesh draws)
        let vs = match self.object(op, s.vs)? {
            Object::Shader(v) if matches!(v.stage(), ShaderStage::Vertex | ShaderStage::Mesh) => {
                v.clone()
            }
            _ => {
                return Err(ExecError::WrongKind {
                    op,
                    id: s.vs,
                    expected: "vertex shader",
                });
            }
        };
        let ps = match s.ps {
            0 => None,
            id => match self.object(op, id)? {
                Object::Shader(c) if c.stage() == ShaderStage::Pixel => Some(c.clone()),
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "pixel shader",
                    });
                }
            },
        };
        let layout = match s.input_layout {
            0 => None,
            id => match self.object(op, id)? {
                Object::InputLayout(l) => Some(l.clone()),
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "input layout",
                    });
                }
            },
        };
        // id 0 = D3D11 default: no blending, all channels written.
        let blend = match s.blend {
            0 => BlendState::default(),
            id => match self.object(op, id)? {
                Object::Blend(b) => **b,
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "blend state",
                    });
                }
            },
        };
        let raster = match s.rasterizer {
            0 => formats::Raster::default(),
            id => match self.object(op, id)? {
                Object::Rasterizer(r) => *r,
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "rasterizer state",
                    });
                }
            },
        };
        let depth_stencil = match s.depth_stencil {
            0 => self.default_dss.clone(),
            id => match self.object(op, id)? {
                Object::DepthStencil(d) => d.clone(),
                _ => {
                    return Err(ExecError::WrongKind {
                        op,
                        id,
                        expected: "depth stencil state",
                    });
                }
            },
        };
        // (mesh shaders make their own primitives: no topology needed)
        let primitive = formats::primitive(s.topology)
            .or((vs.stage() == ShaderStage::Mesh).then_some(vmmate_metal::Primitive::Triangle))
            .ok_or(ExecError::Unsupported {
                op,
                what: "primitive topology",
            })?;
        Ok(StateObjects {
            vs,
            ps,
            layout,
            blend,
            raster,
            depth_stencil,
            primitive,
        })
    }

    /// Ext::PrewarmPipeline (protocol 1.10, D3D12 CreateGraphicsPipelineState): the key the
    /// first draw with this state will compute (`update_pipeline`), from the PSO's
    /// attachment formats instead of a pass, built on a prewarm worker. The draw then
    /// takes the built pipeline, waits for the build in progress, or builds it itself if
    /// the job has not started (never twice: the slot). Only with dynamic strides (the
    /// strides come with the draw's bindings otherwise). A hint that does not resolve
    /// (unknown ids, formats the executor has no attachment format for) builds nothing; a
    /// key that differs from the draw's (an attachment format the PSO did not declare)
    /// only costs the worker's build. Hints are capped per executor (the manifest's
    /// MAX_PIPELINES / MAX_COMPUTES, with its entries).
    pub(crate) fn prewarm_pipeline_hint(&mut self, op: u16, s: &PipelineState) {
        // the app states its pipelines: start-up guesses would only duplicate them
        self.pairing = None;
        self.guess_wait.clear();
        if !crate::prewarm::hints_enabled() || !self.bind.dynamic_strides {
            return;
        }
        // (shaders still translating on the pool are not waited for: the worker waits)
        let Ok(st) = self.resolve_objects(op, s) else {
            return;
        };
        let mut colors = [None; pipeline::COLOR_SLOTS];
        for (c, &f) in colors.iter_mut().zip(&s.rt_formats) {
            if f != 0 {
                let Some(p) = formats::pixel_format(f) else {
                    return;
                };
                *c = Some(p);
            }
        }
        let depth = match s.depth_format {
            0 => None,
            f => match formats::pixel_format(f) {
                Some(p) => Some(p),
                None => return,
            },
        };
        // as View::depth_unorm for the DSV formats (D24_UNORM_S8_UINT and its typeless
        // family, D16_UNORM)
        let depth_unorm = match s.depth_format {
            44 | 45 => 16_777_215u32,
            55 => 65_535,
            _ => 0,
        };
        let samples = s.sample_count;
        // (no prewarm for mesh pipelines yet: the first DispatchMesh builds one)
        if !matches!(samples, 1 | 2 | 4 | 8) || st.vs.stage() == ShaderStage::Mesh {
            return;
        }
        // The key for a vertex shader that writes SV_RenderTargetArrayIndex or not: its reflection
        // is known once it is translated. Translating: the slot is registered under both, the
        // worker builds the one it turns out to be. The other can never be a draw's key (a
        // shader index is one bytecode, whose writes_layer does not change); it leaves the
        // pending map when a draw takes its sibling (`PipelineCache::expect_either`).
        let key = |writes_layer: bool| {
            pipeline::draw_key(&pipeline::KeyParts {
                vs: st.vs.handle().index,
                writes_layer,
                ps: st.ps.as_ref().map_or(u32::MAX, |p| p.handle().index),
                layout: st.layout.as_deref(),
                strides: None,
                colors,
                depth,
                depth_unorm,
                samples,
                blend: st.blend,
                primitive: st.primitive,
                topology: s.topology,
                sample_mask: s.sample_mask,
                bias: st.raster.bias[0],
                gs: u32::MAX,
                tess: (u32::MAX, u32::MAX),
            })
        };
        let keys = match st.vs.try_get() {
            Some(vs) => [key(vs.writes_layer); 2],
            None => [key(false), key(true)],
        };
        // nothing for a key with a pipeline or a job (a seed entry, an earlier hint, a guess, a
        // skipped draw: `hint_pipeline` knows those; a lookahead build: only the cache does, and
        // that build is the hint's from here)
        if !self.pipelines.guessable(&keys) {
            self.pipelines.keep_for_hint(&keys);
            return;
        }
        let dev = &self.device;
        let pw = self.prewarm.get_or_insert_with(|| {
            crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
        });
        if let Some(slot) = pw.hint_pipeline(
            dev,
            keys,
            st.vs.clone(),
            st.ps.clone(),
            st.layout.clone(),
            colors,
            depth,
            true,
        ) {
            self.pipelines.expect_either(keys, slot);
        }
    }

    /// Ext::PrewarmCompute (protocol 1.10, D3D12 CreateComputePipelineState): compute
    /// shader `id`'s pipeline built on a prewarm worker.
    pub(crate) fn prewarm_compute_hint(&mut self, op: u16, id: u32) {
        if !crate::prewarm::hints_enabled() {
            return;
        }
        let c = match self.object(op, id) {
            Ok(Object::Shader(c)) => c.clone(),
            _ => return,
        };
        let dev = &self.device;
        self.prewarm
            .get_or_insert_with(|| crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone()))
            .hint_compute(dev, &c);
    }

    /// The input layout of `desc` (offsets resolved), interned by its elements so identical
    /// layouts share pipelines, and told to prewarm: CreateInputLayout's, and the shader replay's
    /// for a seed's layouts (`replay`). None: an element format with no vertex format.
    pub(crate) fn input_layout(
        &mut self,
        desc: Vec<vmmate_gpucmd::manifest::Element>,
    ) -> Option<Arc<InputLayout>> {
        let mut out = Vec::with_capacity(desc.len());
        for e in &desc {
            let (format, size) = formats::vertex_format(e.format)?;
            out.push(Element {
                semantic: e.semantic.clone(),
                index: e.index,
                format,
                size,
                slot: u32::from(e.slot),
                offset: e.offset,
                class: formats::vertex_class(e.format),
                step: e.step,
            });
        }
        let serial = match self.layout_ids.get(&desc) {
            Some(&s) => s,
            None => {
                self.layout_serial += 1;
                self.layout_ids.insert(desc.clone(), self.layout_serial);
                self.layout_serial
            }
        };
        let layout = Arc::new(InputLayout {
            serial,
            elements: out,
            desc,
        });
        if let Some(pw) = self.prewarm.as_mut() {
            let mut ready = Vec::new();
            let ids = &self.layout_ids;
            pw.layout_created(
                &self.device,
                &layout,
                &|d| ids.get(d).copied(),
                self.bind.dynamic_strides,
                &mut ready,
            );
            for (k, slot) in ready {
                self.pipelines.expect(k, slot);
            }
        }
        Some(layout)
    }

    /// Prewarm hears of a created shader, translated or still on the pool: jobs whose last
    /// missing part it was start (their worker waits for the translations).
    pub(crate) fn shader_created(&mut self, c: &crate::shader::Created) {
        self.startup.shader(std::time::Instant::now());
        if self.prewarm.is_none() && crate::prewarm::create_enabled() {
            self.prewarm = Some(crate::prewarm::Prewarm::empty(
                &self.device,
                self.pipelines.mtl4.clone(),
            ));
        }
        if let Some(pw) = self.prewarm.as_mut() {
            let mut ready = Vec::new();
            let ids = &self.layout_ids;
            pw.shader_created(
                &self.device,
                c,
                &|d| ids.get(d).copied(),
                self.bind.dynamic_strides,
                &mut ready,
            );
            for (k, slot) in ready {
                self.pipelines.expect(k, slot);
            }
        }
        self.cold_create();
    }

    /// A present: ends the start-up phase once the prewarm queues stayed empty for the quiet
    /// period (or at its cap), prints the `startup:` line and takes the workers back to their
    /// QoS class (a prewarm made after the end is taken back at the next present).
    fn startup_present(&mut self) {
        if self.startup.ended() {
            if let Some(pw) = self.prewarm.as_mut() {
                pw.end_startup();
            }
            return;
        }
        let idle = self
            .prewarm
            .as_ref()
            .is_none_or(crate::prewarm::Prewarm::idle);
        let now = std::time::Instant::now();
        if let Some(why) = self.startup.present(now, idle, crate::startup::quiet()) {
            if let Some(pw) = self.prewarm.as_mut() {
                pw.end_startup();
            }
            // start-up pipelines end with the phase (guesses already queued still build)
            self.pairing = None;
            self.guess_wait = Vec::new();
            if let Some(m) = &self.pipelines.mtl4 {
                m.set_first_base(false);
            }
            self.print_startup(why);
        }
    }

    /// The `startup:` line and SUC2's `startup-pipes:` line from the counters as they are now,
    /// each one whole write (startup.rs).
    pub(crate) fn print_startup(&mut self, why: crate::startup::Why) {
        let s = self.stats();
        crate::startup::print(&crate::startup::line(
            &s,
            why,
            self.startup.elapsed(std::time::Instant::now()),
            self.startup.presents(),
            crate::startup::mode(),
        ));
        crate::startup::print(&crate::startup::pipes_line(&s, why, self.pipes));
        self.print_lookahead(why);
    }

    /// The one way to ask the prewarm pool for a pipeline now, single flight
    /// (docs/designs/compile-lookahead.md): the compile lookahead calls it for a draw queued in
    /// the ring (`Origin::Lookahead`), a live draw that does not wait for its pipeline may
    /// (`Origin::Draw`). Not behind `VMMATE_COMPILE_LOOKAHEAD`: only the scan is.
    ///
    /// False, and nothing is queued, when a pipeline is built for one of `build.keys`, when a job
    /// a worker has claimed or one queued here exists for it, or at a cap
    /// (`pipeline::MAX_AHEAD` lookahead builds ahead of the executor, `pipeline::MAX_TRACKED`
    /// tracked). A key whose slot no worker has claimed yet (a seed entry or a hint further back
    /// in the queue, a start-up guess on the idle lane, a skipped draw's job) gets one more job
    /// on that same slot, so it is built now and still once. Otherwise one job builds into a new
    /// slot registered in `PipelineCache::pending`, where the next draw with that key takes it,
    /// waits for it or takes it over, as for any prewarm job.
    pub(crate) fn queue_pipeline_build(
        &mut self,
        build: crate::prewarm::PipelineBuild,
        origin: crate::prewarm::Origin,
    ) -> bool {
        let keys = build.keys;
        let lookahead = matches!(origin, crate::prewarm::Origin::Lookahead { .. });
        let raise = match self.pipelines.queueable(&keys, lookahead) {
            pipeline::Queue::Known | pipeline::Queue::Full => return false,
            pipeline::Queue::New => None,
            pipeline::Queue::Raise(slot) => Some(slot),
        };
        let raised = raise.is_some();
        let dev = &self.device;
        let slot = self
            .prewarm
            .get_or_insert_with(|| crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone()))
            .queue_build(dev, build, raise, origin);
        self.pipelines.track(keys, slot, origin, raised);
        true
    }

    /// A triple the app created together (`VMMATE_STARTUP_PIPELINES=1`, startup-pipelines.md): its
    /// pipeline guessed with the latest draw's output state (else the current or last pass's) and
    /// built on a worker; held until the first draw when no pass was seen yet.
    fn guess(&mut self, t: vmmate_gpucmd::startpipe::Triple) {
        let pass = self
            .pass
            .as_ref()
            .or(self.prev_pass.as_ref())
            .filter(|p| p.depth.is_some() || p.formats.iter().any(Option::is_some));
        let out = self.guess_out.or_else(|| {
            pass.map(|p| pipeline::GuessOut::of_pass(p.formats, p.depth_format(), p.samples as u8))
        });
        match out {
            Some(o) => self.guess_with(t, &o),
            None if self.guess_wait.len() < vmmate_gpucmd::startpipe::MAX_GUESSES => {
                self.guess_wait.push(t);
            }
            None => {}
        }
    }

    /// Queues the guess for `t` with output state `o`; nothing for objects that are gone, without
    /// dynamic strides (the strides are not known before the draw), or for a key with a pipeline or a
    /// job already (`PipelineCache::guessable`: a guess `expect_guess` would drop is never queued).
    fn guess_with(&mut self, t: vmmate_gpucmd::startpipe::Triple, o: &pipeline::GuessOut) {
        if !self.bind.dynamic_strides {
            return;
        }
        let (vs, ps) = match (self.objects.get(&t.vs), self.objects.get(&t.ps)) {
            (Some(Object::Shader(v)), Some(Object::Shader(p)))
                if v.stage() == ShaderStage::Vertex && p.stage() == ShaderStage::Pixel =>
            {
                (v.clone(), p.clone())
            }
            _ => return,
        };
        let layout = match t.layout.map(|id| self.objects.get(&id)) {
            None => None,
            Some(Some(Object::InputLayout(l))) => Some(l.clone()),
            Some(_) => return,
        };
        let keys = pipeline::guess_keys(
            vs.handle().index,
            vs.try_get().map(|s| s.writes_layer),
            ps.handle().index,
            layout.as_ref().map_or(0, |l| l.serial),
            o,
        );
        if !self.pipelines.guessable(&keys) {
            return;
        }
        let dev = &self.device;
        let pw = self.prewarm.get_or_insert_with(|| {
            crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
        });
        let job = crate::prewarm::PipelineJob {
            keys,
            vs,
            ps: Some(ps),
            layout,
            colors: o.colors,
            depth: o.depth,
            dynamic_strides: true,
        };
        if let Some(slot) = pw.guess_pipeline(dev, job) {
            self.pipelines.expect_guess(keys, slot);
        }
    }

    /// Handles a Metal pipeline creation `NSError` when the current pass exceeds conservative tile
    /// bounds: returns `Ok(true)` if `VMMATE_GPU_MRT_DEGRADE=1` trimmed trailing MRTs and the
    /// caller should retry building the pipeline for the narrower `pass.formats`; returns
    /// `Ok(false)` if the pass is now marked `failed` and draws should be skipped cleanly; returns
    /// `Err(ExecError::Pipeline(msg))` unchanged for normal low-footprint passes.
    pub(crate) fn handle_over_budget_pipeline_error(
        &mut self,
        msg: String,
    ) -> Result<bool, ExecError> {
        let Some((orig_sig, formats, count, samples)) = self
            .pass
            .as_ref()
            .map(|p| (p.orig_sig, p.formats, p.count, p.samples))
        else {
            return Err(ExecError::Pipeline(msg));
        };
        if !self
            .tile_limits
            .exceeds_conservative(&formats[..count], samples)
        {
            return Err(ExecError::Pipeline(msg));
        }
        match self.mrt_degrade.on_metal_failure(
            orig_sig,
            &formats[..count],
            samples,
            self.tile_limits,
        ) {
            vmmate_metal::FailureAction::Skip { log } => {
                self.end_encoder();
                self.tbdr.other_encoder();
                self.tbdr.note_tile_rejected();
                // Flush any deferred G-COVER Load::Clear slots before marking the pass
                // failed so EndPass cannot drop them (RP2 M4).
                let mut deferred_clears = Vec::new();
                if let Some(p) = self.pass.as_mut() {
                    if !p.opened && !p.failed {
                        for i in 0..p.count {
                            if let (Load::Clear(rgba), Some(view), Some(parent)) =
                                (p.loads[i], &p.targets[i], &p.parents[i])
                            {
                                deferred_clears.push(HeldClear {
                                    view: view.clone(),
                                    parent: parent.clone(),
                                    layers: p.layers[i],
                                    what: ClearValue::Color(rgba),
                                    elide: None,
                                });
                            }
                        }
                        if let (Some(view), Some(parent)) = (&p.depth, &p.depth_parent) {
                            let d = match p.depth_load {
                                Load::Clear(v) => Some(v),
                                _ => None,
                            };
                            let st = match p.stencil_load {
                                Load::Clear(v) => Some(v),
                                _ => None,
                            };
                            if d.is_some() || st.is_some() {
                                deferred_clears.push(HeldClear {
                                    view: view.clone(),
                                    parent: parent.clone(),
                                    layers: p.depth_layers,
                                    what: ClearValue::DepthStencil(d, st),
                                    elide: None,
                                });
                            }
                        }
                    }
                    p.cover_load_mask = 0;
                    p.first_draw_checked = true;
                    p.failed = true;
                }
                if self.tbdr.cover_on() {
                    self.tbdr.clear_pg_srvs();
                }
                for hc in &deferred_clears {
                    self.encode_clear(hc);
                }
                if log {
                    eprintln!(
                        "vmmate-gpu: over-budget render pipeline failed ({msg}); skipping draws \
                         (set VMMATE_GPU_MRT_DEGRADE=1 to trim trailing MRTs on failure)"
                    );
                }
                self.report(ExecError::Pipeline(msg));
                Ok(false)
            }
            vmmate_metal::FailureAction::RetryTrimmed { keep_len, log } => {
                self.end_encoder_mid_pass();
                self.tbdr.note_tile_degraded();
                if log {
                    eprintln!(
                        "vmmate-gpu: VMMATE_GPU_MRT_DEGRADE trimming failed pipeline pass \
                         ({msg}) from {count} to {keep_len} colour slots"
                    );
                }
                let mut dropped_clears = Vec::new();
                if let Some(p) = self.pass.as_mut() {
                    for i in keep_len..count {
                        if let (Load::Clear(rgba), Some(view), Some(parent)) =
                            (p.loads[i], &p.targets[i], &p.parents[i])
                        {
                            dropped_clears.push(HeldClear {
                                view: view.clone(),
                                parent: parent.clone(),
                                layers: p.layers[i],
                                what: ClearValue::Color(rgba),
                                elide: None,
                            });
                        }
                        p.targets[i] = None;
                        p.formats[i] = None;
                        p.parents[i] = None;
                        p.loads[i] = Load::DontCare;
                    }
                    p.count = keep_len;
                    let keep_mask = if keep_len >= COLOR_SLOTS {
                        u8::MAX
                    } else {
                        (1u8 << keep_len) - 1
                    };
                    p.cover_load_mask &= keep_mask;
                }
                for hc in &dropped_clears {
                    self.encode_clear(hc);
                }
                self.bind.pipe_dirty = true;
                Ok(true)
            }
        }
    }

    /// Looks up (or builds) the pipeline for the current state and pass. False: the draw is
    /// skipped this time (`VMMATE_SKIP_DRAW=1`: its pipeline builds on a worker meanwhile;
    /// the state stays dirty, so the next draw looks again).
    fn update_pipeline(&mut self, op: u16) -> Result<bool, ExecError> {
        if self.mesh_misuse() {
            return Ok(false);
        }
        let (Some(st), Some(pass)) = (self.bind.state.as_ref(), self.pass.as_ref()) else {
            return Err(ExecError::NoState { op });
        };
        let key = pipeline::draw_key(&key_parts(st, pass, &self.bind));
        // `pipeonce`: a key already built is looked up once, here; the checks below that only
        // matter on a first use are skipped for it (without the cut each does its own lookup)
        let cached = crate::drawcost::on(crate::drawcost::Cut::PipeOnce)
            .then(|| self.pipelines.cached(&key))
            .flatten();
        // compile lookahead: a first use is about to cost milliseconds, so the pipelines of the
        // draws queued behind this one start building now (nothing on a draw that hits the cache
        // with the switch off, one more map lookup with it on)
        let first_us = self.pipelines.build_us;
        if self.lookahead.on && cached.is_none() && !self.pipelines.has_built(&key) {
            self.lookahead.missed();
            self.look_ahead(Some(key));
        }
        // a GPU-route indirect draw on a pipeline not ready yet: its arguments first, and no
        // compile for one that draws nothing (GI1 FFXV: compiles behind a full ring). Its
        // pipeline builds on a prewarm worker meanwhile, so a draw that stays empty reads its
        // arguments (and syncs) only until the build is ready.
        if let Some(a) = self.indirect.miss_args.take() {
            let ready = match cached {
                Some(_) => Some(true),
                None => self.pipelines.ready_within(&key, std::time::Duration::ZERO),
            };
            if ready != Some(true) && self.args_empty(op, &a)? {
                self.stats.indirect_skipped_uncompiled += 1;
                let (Some(st), Some(pass)) = (self.bind.state.as_ref(), self.pass.as_ref()) else {
                    return Err(ExecError::NoState { op });
                };
                let mut queued = false;
                if ready.is_none() && (key.tess.0 == u32::MAX || crate::prewarm::tess_enabled()) {
                    let dev = &self.device;
                    let pw = self.prewarm.get_or_insert_with(|| {
                        crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
                    });
                    if let Some(slot) = pw.submit_draw(
                        dev,
                        key,
                        st.vs.clone(),
                        st.ps.clone(),
                        self.bind.gs.clone(),
                        self.bind.tess.clone(),
                        st.layout.clone(),
                        pass.formats,
                        pass.depth_format(),
                        self.bind.dynamic_strides,
                    ) {
                        self.pipelines.expect(key, slot);
                        queued = true;
                    }
                }
                if ready.is_none() && !queued {
                    self.stats.indirect_miss_unqueued += 1;
                }
                return Ok(false);
            }
        }
        let (Some(st), Some(pass)) = (self.bind.state.as_ref(), self.pass.as_ref()) else {
            return Err(ExecError::NoState { op });
        };
        let inputs = Inputs {
            vs: &st.vs,
            ps: st.ps.as_deref(),
            layout: st.layout.as_deref(),
            colors: &pass.formats,
            depth: pass.depth_format(),
            bound: (0..pipeline::VERTEX_SLOTS)
                .filter(|&s| self.bind.vbs[s].is_some())
                .fold(0, |m, s| m | 1 << s),
            op,
            dynamic_strides: self.bind.dynamic_strides,
            gs: self.bind.gs.as_deref(),
            so: self.bind.so.as_deref(),
            so_origin: self.bind.so12.is_some(),
            topology: st.topology,
            tess: self.bind.tess.as_ref().map(|(h, d)| (&**h, &**d)),
        };
        if self.skip.on && cached.is_none() && !self.pipelines.has_built(&key) {
            let class = crate::prewarm::DrawClass {
                so: self.bind.so.is_some(),
                uav_writes: crate::prewarm::draw_writes_uavs(
                    &st.vs,
                    st.ps.as_deref(),
                    self.bind.gs.as_deref(),
                    self.bind.tess.as_ref().map(|(h, d)| (&**h, &**d)),
                ),
                tess_off: key.tess.0 != u32::MAX && !crate::prewarm::tess_enabled(),
                readback_target: pass
                    .targets
                    .iter()
                    .chain(&pass.parents)
                    .chain([&pass.depth, &pass.depth_parent])
                    .flatten()
                    .any(|t| self.skip.marked(&**t)),
                kept_target: !pass.skip_ok,
            };
            if class.skippable() && self.skip.may_skip(&key) {
                let left = self.skip.left();
                let t0 = std::time::Instant::now();
                let ready = self.pipelines.ready_within(&key, left);
                self.skip.spend(t0.elapsed());
                match ready {
                    Some(true) => {}
                    Some(false) => {
                        self.skip.skipped(key);
                        self.stats.skipped_draws += 1;
                        return Ok(false);
                    }
                    None => {
                        let dev = &self.device;
                        let pw = self.prewarm.get_or_insert_with(|| {
                            crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
                        });
                        if let Some(slot) = pw.submit_draw(
                            dev,
                            key,
                            st.vs.clone(),
                            st.ps.clone(),
                            self.bind.gs.clone(),
                            self.bind.tess.clone(),
                            st.layout.clone(),
                            pass.formats,
                            pass.depth_format(),
                            self.bind.dynamic_strides,
                        ) {
                            self.pipelines.expect(key, slot);
                            self.skip.skipped(key);
                            self.stats.skipped_draws += 1;
                            return Ok(false);
                        }
                    }
                }
            }
        }
        let built = match cached {
            Some(p) => p.map(|p| (p, false)),
            None => self.pipelines.get_or_build(&self.device, &key, &inputs),
        };
        let (p, fresh) = match built {
            Ok(v) => v,
            Err(ExecError::Pipeline(msg)) => {
                if self.handle_over_budget_pipeline_error(msg)? {
                    return self.update_pipeline(op);
                }
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        if fresh {
            self.skip.drawn(&key);
        }
        // start-up guesses take this draw's output state (plain vertex + pixel draws only)
        let out = (self.pairing.is_some()
            && key.gs == u32::MAX
            && key.tess.0 == u32::MAX
            && self.bind.so.is_none())
        .then(|| {
            let class = match st.primitive {
                vmmate_metal::Primitive::Point => 1,
                vmmate_metal::Primitive::Line | vmmate_metal::Primitive::LineStrip => 2,
                _ => 3,
            };
            pipeline::GuessOut::of_key(&key, pass.formats, pass.depth_format(), class)
        });
        // built classic while its Metal 4 base was not ready: a worker builds the base
        if fresh && let Some(part) = p.base_wanted {
            let dev = &self.device;
            self.prewarm
                .get_or_insert_with(|| {
                    crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
                })
                .submit_base(
                    dev,
                    key,
                    part,
                    st.vs.clone(),
                    st.ps.clone(),
                    st.layout.clone(),
                    pass.formats,
                    pass.depth_format(),
                    self.bind.dynamic_strides,
                );
        }
        // (`VMMATE_PREWARM_TESS=0`: tessellation pipelines stay out of the manifest)
        if fresh
            && (key.tess.0 == u32::MAX || crate::prewarm::tess_enabled())
            && let Some(r) = self.record.as_mut()
        {
            let rec = crate::prewarm::record_of(
                &key,
                &st.vs,
                st.ps.as_deref(),
                self.bind.gs.as_deref(),
                self.bind.tess.as_ref().map(|(h, d)| (&**h, &**d)),
                st.layout.as_deref(),
                self.bind.so.is_some(),
            );
            if let Some(rec) = rec {
                let tess = self.bind.tess.as_ref();
                r.pipeline(
                    rec,
                    &[
                        Some(&*st.vs),
                        st.ps.as_deref(),
                        self.bind.gs.as_deref(),
                        tess.map(|(h, _)| &**h),
                        tess.map(|(_, d)| &**d),
                    ],
                );
            }
        }
        if self.untracked {
            // G1: the stages that store to memory (UAVs, stream output); other binds are reads
            use vmmate_metal::untracked::stores;
            let uav = |s: &crate::shader::Shader| !s.uavs.is_empty();
            let mut m = stores::NONE;
            if uav(&st.vs)
                || self.bind.so.is_some()
                || self.bind.gs.as_deref().is_some_and(uav)
                || self
                    .bind
                    .tess
                    .as_ref()
                    .is_some_and(|(h, d)| uav(h) || uav(d))
            {
                m |= stores::VERTEX | stores::OBJECT | stores::MESH;
            }
            if st.ps.as_deref().is_some_and(uav) {
                m |= stores::FRAGMENT;
            }
            p.state.set_stage_stores(m);
        }
        self.bind.set_pipeline(p);
        if let Some(o) = out {
            self.guess_out = Some(o);
            for t in std::mem::take(&mut self.guess_wait) {
                self.guess_with(t, &o);
            }
        }
        // a slow first use: the producer wrote more commands meanwhile
        if self.lookahead.on
            && fresh
            && self.pipelines.build_us - first_us >= crate::lookahead::SLOW_FIRST_USE_US
        {
            self.look_ahead(None);
        }
        Ok(true)
    }

    fn draw(
        &mut self,
        op: u16,
        range: bind::Range,
        instances: (u32, u32),
        base_vertex: i32,
    ) -> Result<(), ExecError> {
        if self.pass.is_none() {
            return Err(ExecError::NoPass { op });
        }
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return Ok(());
        }
        if self.bind.state.is_none() {
            return Err(ExecError::NoState { op });
        }
        if self.mesh_misuse() {
            return Ok(());
        }
        if self.bind.gs_broken {
            self.stats.gs_dropped += 1;
            return Ok(());
        }
        // D3D: patch lists draw only through a hull and a domain shader, and those only
        // with patch lists
        let patch_list = self
            .bind
            .state
            .as_ref()
            .is_some_and(|s| crate::tess::patch_points(s.topology).is_some());
        if self.bind.tess_broken || patch_list != self.bind.tess.is_some() {
            self.stats.tess_dropped += 1;
            return Ok(());
        }
        // (stream output with nothing rasterized and no target bound still runs: the GPU
        // counts the primitives needed, SO statistics)
        let (bind::Range::Vertices { count, .. } | bind::Range::Indexed { count, .. }) = range;
        // (D3D12 targets: the filled sizes stay on the GPU, `so12.rs`)
        if count != 0 && instances.1 != 0 && self.bind.so12.is_none() {
            self.so_starts(op)?;
        }
        // stream output writes buffers a later pre-pass of the pass may read (design 12.26)
        if self.bind.so.is_some() {
            self.tess_hoist.wrote = true;
        }
        // (again: reading stream-output sizes may have committed the pass's work)
        let Some(pass) = &self.pass else {
            return Err(ExecError::NoPass { op });
        };
        if pass.failed {
            return Ok(());
        }
        let Some(st) = &self.bind.state else {
            return Err(ExecError::NoState { op });
        };
        // D3D: nothing drawn (a SampleMask without any of the pass's samples covers no
        // sample, so no color, depth or stencil is written). Stream output does not depend
        // on the sample mask: such a draw still streams (and counts).
        if count == 0
            || instances.1 == 0
            || (st.sample_mask & pass.sample_bits() == 0 && self.bind.so.is_none())
        {
            return Ok(());
        }
        self.lazy_depth_check_draw(op)?;
        if self.bind.pipe_dirty && !self.update_pipeline(op)? {
            return Ok(());
        }
        // The CPU reads the index buffer (range check) and short constant buffers
        // (padding): GPU writes to them must have landed (commits and waits if pending).
        for b in self.cpu_read_buffers(range) {
            self.cpu_current(op, &b, crate::SyncCause::Draw)?;
        }
        if self.bind.upload_ring {
            self.upload_ring_budget(op)?;
        }
        // Tessellation: realize any deferred G-COVER Load::Clear before the compute
        // pre-pass so it never executes ahead of the pass's clear (RP2 H3).
        let tess = self
            .bind
            .pipeline
            .as_ref()
            .and_then(|p| p.tess.clone().map(|t| (t, p.used_slots)));
        if tess.is_some() && self.has_deferred_pass_clears() {
            self.open_pass();
        }
        let prepass = match &tess {
            Some((t, used)) => match self.tess_prepass(op, range, instances, t, *used)? {
                Some(p) => Some(p),
                None => return Ok(()),
            },
            None => None,
        };
        // D3D11 orders a draw's pixel shader UAV writes before the next draw. Metal does
        // not within a render encoder, and on Apple GPUs a fragment -> fragment memory
        // barrier inside the encoder did not order them either (measured: a reader draw
        // saw stale words under load); the pass is split instead: the encoder ends and
        // reopens with Load (new encoders are ordered by hazard tracking, or for G1's untracked
        // resources by the dependency engine's fences, the binds being re-sent). Costs a tile
        // store + load, only after UAV-writing draws (ER1, `resume`: only when this draw
        // depends on what they wrote).
        if self.encoder_open() && self.uav_split() {
            self.note_break(crate::tbdr::BreakCause::UavSplit);
            self.end_encoder_mid_pass();
        }
        // stream output writes buffers later draws may read (ER1: not named one by one)
        if self.bind.so.is_some() {
            self.er1.pending.add_opaque();
        }
        // D3D12 stream output: the filled-size words the draw starts from (a blit: before the
        // render encoder opens)
        let so12_snap = if self.bind.so12.is_some() {
            self.so12_snapshot(op)?
        } else {
            None
        };
        // An attachment-less pass sized to an earlier, smaller viewport reopens larger.
        if self.encoder_open() && self.empty_pass_outgrown() {
            self.note_break(crate::tbdr::BreakCause::EmptyGrow);
            self.end_encoder();
        }
        // BLIND: a draw touching a blind depth/stencil aspect ends the encoder first
        self.blind_check();
        // G-COVER (`VMMATE_TBDR_COVER=log|1`, default off): prove whether the pass's
        // first draw unconditionally overwrites every pixel and stored channel of any
        // `Load::Load` colour slot, upgrading proved slots to `Load::DontCare` before
        // `open_pass()` creates the Metal render encoder.
        if self.tbdr.cover_observing()
            && self
                .pass
                .as_ref()
                .is_some_and(|p| p.cover_load_mask != 0 && !p.first_draw_checked)
        {
            self.eval_first_draw_cover(op, range, instances, base_vertex);
        }
        let cover_opened = if !self.encoder_open() {
            self.open_pass_cover()
        } else {
            None
        };
        let draw_res: Result<bool, ExecError> = (|| {
            if self.pass.as_ref().is_some_and(|p| p.failed) {
                return Ok(false);
            }
            // If `open_pass` trimmed trailing MRTs under `VMMATE_GPU_MRT_DEGRADE=1`, rebuild/rebind
            // the render pipeline to match the narrower `pass.formats` (and reopen if a pipeline
            // failure trimmed further) before preparing the encoder.
            while self.bind.pipe_dirty {
                if !self.update_pipeline(op)? {
                    return Ok(false);
                }
                if !self.encoder_open() {
                    self.open_pass();
                }
                if self.pass.as_ref().is_some_and(|p| p.failed) {
                    return Ok(false);
                }
            }
            self.occlusion_draw();
            if self.bind.so.is_some() {
                self.tbdr.pg_opaque();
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
            let Some(prim) = self.bind.prepare(
                e,
                op,
                (pass.width, pass.height),
                range,
                has_depth,
                &self.device,
                instances,
                &self.dummy,
            )?
            else {
                return Ok(false); // scissored away entirely
            };
            // Heap ranges (protocol 1.19, `dheap`): each stage's heaps at buffer(29), their
            // hazard sets declared once per encoder. Geometry shader draws (mesh functions with
            // their own buffer layout) do not take them yet.
            if self.bind.gs.as_ref().is_some_and(|g| g.heap_args) {
                return Err(ExecError::Unsupported {
                    op,
                    what: "heap ranges in a geometry shader",
                });
            }
            // A tessellated draw's vertex stage runs the domain shader (its heaps: stage
            // DOMAIN_HEAPS); the vertex shader ran in the pre-pass.
            let ds_heap = if tess.is_some() {
                self.bind
                    .tess
                    .as_ref()
                    .map(|(_, d)| (d.heap_args, d.heap_uavs))
            } else {
                None
            };
            if let Some(st) = self.bind.state.as_ref()
                && let vs_heap = ds_heap.unwrap_or((st.vs.heap_args, st.vs.heap_uavs))
                && (vs_heap.0 || st.ps.as_ref().is_some_and(|p| p.heap_args))
            {
                if self
                    .bind
                    .pipeline
                    .as_ref()
                    .is_some_and(|p| p.mesh.is_some())
                {
                    return Err(ExecError::Unsupported {
                        op,
                        what: "heap ranges in a geometry shader draw",
                    });
                }
                self.tbdr.pg_opaque();
                let ps_heap = st.ps.as_ref().is_some_and(|p| p.heap_args);
                // any stage writing through UAV records (a vertex shader's too)
                let writes =
                    (vs_heap.0 && vs_heap.1) || st.ps.as_ref().is_some_and(|p| p.heap_uavs);
                let mut stages = Vec::with_capacity(2);
                if vs_heap.0 {
                    stages.push(if ds_heap.is_some() {
                        crate::dheap::DOMAIN_HEAPS
                    } else {
                        0
                    });
                }
                if ps_heap {
                    stages.push(1);
                }
                let ids = self.heaps.for_encoder(
                    &stages,
                    (false, self.bind.encoders),
                    writes,
                    serial,
                    &mut self.stats.heap_hazard_decls,
                );
                // MTLRenderStageVertex | Fragment
                e.use_resources(&ids, writes, 3);
                vmmate_bstats::unix::add(vmmate_bstats::col::USE_RES_IDS, ids.len() as u64);
                for &si in &stages {
                    let (args, dummy) = self.heaps.args(si, &self.dummy);
                    if dummy {
                        e.use_resources(&[self.dummy.raw()], false, 3);
                    }
                    // (stage table: vertex 0 for the vertex or domain shader, pixel 1)
                    let vertex = si != 1;
                    e.set_bytes(vertex, vmmate_dxil::msl::HEAP_ARGS_SLOT, &args);
                    self.bind.cb_dirty(if vertex { 0 } else { 1 }, 13);
                }
                if writes {
                    self.bind.ps_wrote = true;
                    self.tess_hoist.wrote = true;
                    if let Some(d) = self.dump.as_mut()
                        && d.tracing()
                    {
                        d.note_pass_heap_uavs();
                    }
                    self.er1.pending.add_opaque();
                }
                // the batch keeps the heaps read with ER2 (their records name what they reach)
                crate::hazard::batch_heap_draw(&mut self.batch, &self.heaps, self.er2, &stages);
                self.stats.heap_draws += 1;
            }
            // ER1 notes every draw's bindings from the encoder's first (field by field: `e`
            // borrows the encoder)
            if self.passopt.resume && self.er1.mode != vmmate_gpucmd::resume::Mode::Off {
                let er1 = &mut self.er1;
                er1.tracker.note_draw(&mut er1.pending, er1.indirect);
            }
            // UAV writes of the graphics stages: their buffers' serials (an indirect draw's kernel
            // is never hoisted ahead of them, `exec/indirect.rs`) and the pass split after the
            // draw. The translator refuses vertex-stage UAVs today; a vertex shader that declares
            // them is recorded as the pixel shader is, so admitting them later keeps the order.
            let mut wrote = false;
            if let Some(st) = self.bind.state.as_ref() {
                for sh in std::iter::once(&st.vs)
                    .chain(st.ps.as_ref())
                    .filter(|s| !s.uavs.is_empty())
                {
                    wrote = true;
                    for &(n, _) in &sh.uavs {
                        let u = self.bind.uavs[n as usize].as_ref();
                        if let Some((b, _, _)) = u.and_then(|u| u.words.as_ref()) {
                            b.gpu_writes(serial);
                        }
                        if sh.uav_counters & 1u8.checked_shl(u32::from(n)).unwrap_or(0) != 0
                            && let Some(c) = u.and_then(|u| u.counter.as_ref())
                        {
                            c.buf.gpu_writes(serial);
                        }
                    }
                }
            }
            if wrote {
                self.bind.ps_wrote = true;
                self.tess_hoist.wrote = true;
                // the frame dump copies a pass's pixel-shader UAVs when it ends (`dump`)
                if let Some(d) = self.dump.as_mut()
                    && d.tracing()
                    && let Some(st) = self.bind.state.as_ref()
                {
                    for sh in std::iter::once(&st.vs).chain(st.ps.as_ref()) {
                        for &(n, _) in &sh.uavs {
                            if let Some(u) = self.bind.uavs[n as usize].as_ref() {
                                d.note_pass_uav(n, u);
                            }
                        }
                    }
                }
                self.er1.tracker.uav_writes(&mut self.er1.pending);
            }
            // D24 depth bias: the constant part in the vertex function (pipeline `zbias`),
            // the slope-scaled part stays Metal's
            if let Some(st) = self.bind.state.as_ref()
                && let Some(b) = self.pass.as_ref().and_then(|p| z_bias(p, st, &self.bind))
            {
                let mut r = st.raster;
                r.bias[0] = 0.0;
                e.set_raster(&r);
                e.set_bytes(true, vmmate_dxbc::msl::ZBIAS_SLOT, &b.to_le_bytes());
            }
            // Tessellation: the domain shader (vertex stage) reads the pre-pass's buffers
            if let (Some((t, _)), Some(pp), Some((_, ds))) =
                (&tess, &prepass, self.bind.tess.clone())
            {
                use crate::bind::StageBinding;
                use crate::encode::MeshStage::Vertex;
                // (its heap ranges' VmmHeapArgs went to the vertex stage above)
                for b in self
                    .bind
                    .stage_bindings(op, &self.device, bind::DS_STAGE, &ds)?
                {
                    match b {
                        StageBinding::Buffer(slot, buf, off) => {
                            e.set_mesh_stage_buffer(Vertex, slot, &buf, off)
                        }
                        StageBinding::Bytes(slot, data) => {
                            e.set_mesh_stage_bytes(Vertex, slot, &data)
                        }
                        StageBinding::Texture(slot, tex) => {
                            e.set_mesh_stage_texture(Vertex, slot, &tex)
                        }
                        StageBinding::Sampler(slot, sm) => {
                            e.set_mesh_stage_sampler(Vertex, slot, &sm)
                        }
                    }
                }
                use vmmate_dxil::msl::tess as dt;
                let sc = &pp.scratch;
                if let Some(iso) = &sc.iso {
                    // isolines (tess.rs): the domain kernel's line strips, sized on the GPU
                    e.set_mesh_stage_buffer(
                        Vertex,
                        vmmate_dxbc::msl::tess::ISO_OUT_SLOT,
                        &iso.verts.0,
                        iso.verts.1,
                    );
                    e.draw_indexed_indirect(
                        vmmate_metal::Primitive::LineStrip,
                        (&iso.indices.0, iso.indices.1),
                        (&iso.args.0, iso.args.1),
                    );
                    self.bind.vertex_stage_clobbered();
                    self.stats.tess_draws += 1;
                    self.stats.draws += 1;
                    self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
                    return Ok(true);
                }
                e.set_mesh_stage_buffer(Vertex, dt::CPOUT_SLOT, &sc.cpout.0, sc.cpout.1);
                e.set_mesh_stage_buffer(Vertex, dt::PC_SLOT, &sc.pc.0, sc.pc.1);
                e.set_mesh_stage_bytes(Vertex, vmmate_dxbc::msl::gs::DRAW_SLOT, &pp.draw);
                e.draw_patches(&sc.factors.0, sc.factors.1, t.shape.output_cps, pp.patches);
                self.bind.vertex_stage_clobbered();
                self.stats.tess_draws += 1;
                self.stats.draws += 1;
                self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
                return Ok(true);
            }
            // Geometry shader: one mesh draw (object function = vertex shader, mesh function
            // = geometry shader; vmmate-dxbc gs.rs).
            if let Some(m) = self.bind.pipeline.as_ref().and_then(|p| p.mesh) {
                let prims = self.bind.prepare_mesh(
                    e,
                    op,
                    range,
                    instances,
                    &self.device,
                    &m,
                    &self.dummy,
                )?;
                if self.bind.so.is_some() && self.bind.so12.is_some() {
                    self.bind.prepare_so12(
                        e,
                        op,
                        (&self.dummy, &self.so_stats, so12_snap.as_ref()),
                        (prims, instances.1),
                        serial,
                    )?;
                    self.stats.so_draws += 1;
                    self.so_marked = true;
                } else if self.bind.so.is_some() {
                    self.bind.prepare_so(
                        e,
                        op,
                        &self.device,
                        (&self.dummy, &self.so_stats),
                        prims,
                        instances.1,
                        m.topology,
                        serial,
                    )?;
                    self.stats.so_draws += 1;
                    self.so_marked = true;
                }
                let total = u64::from(prims) * u64::from(instances.1);
                let groups = total.div_ceil(u64::from(m.prims_per_group.max(1)));
                if groups > 0 {
                    let groups = u32::try_from(groups).map_err(|_| ExecError::BadValue {
                        op,
                        what: "geometry shader draw size",
                    })?;
                    e.draw_mesh_threadgroups(groups, m.object_threads, 1);
                    self.stats.gs_draws += 1;
                    self.so_marked = true;
                }
                self.stats.draws += 1;
                self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
                return Ok(groups > 0);
            }
            // an indirect draw (protocol 1.24, `indirect`): the arguments the GPU validated
            if let Some(a) = self.indirect.args.take() {
                indirect::encode(e, prim, &a, self.bind.ib.as_ref()).map_err(|()| {
                    ExecError::Unbound {
                        op,
                        what: "index buffer",
                        slot: 0,
                    }
                })?;
                self.stats.draws += 1;
                self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
                return Ok(true);
            }
            match range {
                bind::Range::Vertices { start, count } => {
                    e.draw(prim, start, count, instances.1, instances.0);
                }
                bind::Range::Indexed { start, count, .. } => {
                    // prepare() checked the index buffer is bound and in range.
                    let Some(ib) = self.bind.ib.as_mut() else {
                        return Err(ExecError::Unbound {
                            op,
                            what: "index buffer",
                            slot: 0,
                        });
                    };
                    let offset = ib.offset as usize + start as usize * ib.size as usize;
                    if offset.is_multiple_of(4) {
                        e.draw_indexed(Indexed {
                            prim,
                            count,
                            ty: ib.ty,
                            buffer: &ib.buffer.buffer,
                            offset,
                            instances: instances.1,
                            base_vertex,
                            base_instance: instances.0,
                        });
                    } else if let Some(n) = (count as usize)
                        .checked_mul(ib.size as usize)
                        .filter(|&n| self.bind.upload_ring && n <= REALIGN_RING_MAX)
                    {
                        // Indices at an offset that is not 4-aligned: Metal needs 4. The
                        // draw's own indices (of the bound format's size) are copied to the upload
                        // ring at a 16-aligned offset (CPU contents current: cpu_current above);
                        // larger ranges keep the twin.
                        if offset
                            .checked_add(n)
                            .is_none_or(|end| end as u64 > ib.buffer.len)
                        {
                            return Err(ExecError::OutOfRange {
                                op,
                                what: "index buffer",
                                slot: 0,
                            });
                        }
                        // SAFETY: a live shared-storage MTLBuffer of at least ib.buffer.len bytes,
                        // offset + n checked above; its GPU writes completed (cpu_current) and CPU
                        // writes happen on this thread.
                        let src = unsafe {
                            std::slice::from_raw_parts(ib.buffer.buffer.contents().add(offset), n)
                        };
                        let (encoding, completed) = self.bind.serials;
                        let (buffer, at) = self
                            .bind
                            .ring
                            .upload_aligned(
                                &self.device,
                                src,
                                crate::ring::DATA_ALIGN,
                                encoding,
                                completed,
                            )
                            .map_err(|m| ExecError::Metal { op, msg: m })?;
                        self.stats.index_realigns += 1;
                        self.stats.index_realign_bytes += n as u64;
                        e.draw_indexed(Indexed {
                            prim,
                            count,
                            ty: ib.ty,
                            buffer: &buffer,
                            offset: at,
                            instances: instances.1,
                            base_vertex,
                            base_instance: instances.0,
                        });
                    } else {
                        // 16-bit indices at a 2-aligned offset: Metal needs 4. Draw the same
                        // indices from a copy shifted down by 2 bytes (built once per buffer
                        // version; the buffer's CPU contents are current: cpu_current above).
                        let version = ib.buffer.version();
                        if ib.buffer.external
                            || ib.shifted.as_ref().is_none_or(|(_, v)| *v != version)
                        {
                            let len = ib.buffer.len as usize;
                            let mut bytes = vec![0u8; len.max(4)];
                            ib.buffer
                                .buffer
                                .read(2, &mut bytes[..len - 2])
                                .map_err(|_| ExecError::OutOfRange {
                                    op,
                                    what: "index buffer",
                                    slot: 0,
                                })?;
                            let twin = self
                                .device
                                .new_buffer_with_bytes(&bytes)
                                .map_err(|m| ExecError::Metal { op, msg: m })?;
                            self.stats.index_realigns += 1;
                            ib.shifted = Some((twin, version));
                        }
                        let (twin, _) = ib.shifted.as_ref().expect("set above");
                        e.draw_indexed(Indexed {
                            prim,
                            count,
                            ty: ib.ty,
                            buffer: twin,
                            offset: offset - 2,
                            instances: instances.1,
                            base_vertex,
                            base_instance: instances.0,
                        });
                    }
                }
            }
            self.stats.draws += 1;
            self.cb_budget.note_work(crate::cbbudget::UNIT_COST);
            Ok(true)
        })();
        // Fail-safe G-COVER commit/rollback (880 M1): commit proved stats only after a draw
        // actually emitted on the encoder; if anything aborted before `e.draw*`, set
        // `Store::DontCare` on the cover-upgraded slots and end the encoder so prior memory
        // stays intact and subsequent draws reopen with `Load::Load`.
        if let Some((cover_mask, (slots, bytes, is_static))) = cover_opened {
            match &draw_res {
                Ok(true) => self.tbdr.record_cover_proved(slots, bytes, is_static),
                Ok(false) | Err(_) => self.rollback_unissued_cover_open(cover_mask),
            }
        }
        draw_res.map(|_| ())
    }

    /// Ext::SetTessShaders (0, 0 = none; both or neither).
    pub(crate) fn set_tess_shaders(&mut self, op: u16, hs: u32, ds: u32) -> Result<(), ExecError> {
        if self.lookahead.on {
            (self.lookahead.live.hs, self.lookahead.live.ds) = (hs, ds);
        }
        if hs == 0 && ds == 0 {
            self.bind.set_tess(None);
            self.bind.tess_broken = false;
            return Ok(());
        }
        let pair = (|| {
            if hs == 0 || ds == 0 {
                return Err(ExecError::BadValue {
                    op,
                    what: "a hull shader without a domain shader (or the reverse)",
                });
            }
            Ok((
                self.shader(op, hs, ShaderStage::Hull)?,
                self.shader(op, ds, ShaderStage::Domain)?,
            ))
        })();
        match pair {
            Ok(p) => {
                self.bind.set_tess(Some(p));
                self.bind.tess_broken = false;
                Ok(())
            }
            Err(e) => {
                // drawn without them the draw would rasterize patches as triangles
                self.bind.set_tess(None);
                self.bind.tess_broken = true;
                Err(e)
            }
        }
    }

    /// Ext::SetGeometryShader (0 = none).
    pub(crate) fn set_geometry_shader(&mut self, op: u16, id: u32) -> Result<(), ExecError> {
        if self.lookahead.on {
            self.lookahead.live.gs = id;
        }
        if let Some(Object::StreamOutput(so)) = self.objects.get(&id) {
            let so = so.clone();
            let gs = (!so.passthrough).then(|| so.shader.clone());
            self.bind.set_gs_so(gs, Some(so));
            self.bind.gs_broken = false;
            return Ok(());
        }
        let gs = match id {
            0 => None,
            id => match self.shader(op, id, ShaderStage::Geometry) {
                Ok(s) => Some(s),
                Err(e) => {
                    // a geometry shader that failed to create: its draws are dropped
                    // (drawn without it they would rasterize the wrong primitives)
                    self.bind.set_gs(None);
                    self.bind.gs_broken = true;
                    return Err(e);
                }
            },
        };
        self.bind.set_gs(gs);
        self.bind.gs_broken = false;
        Ok(())
    }

    /// Ext::CreateStreamOutput.
    pub(crate) fn create_stream_output(
        &mut self,
        op: u16,
        id: u32,
        shader: u32,
        rasterize: bool,
        strides: [u32; 4],
        entries: &[(u8, u8, u8, u8)],
    ) -> Result<(), ExecError> {
        self.fresh(op, id)?;
        let sh = match self.object(op, shader)? {
            Object::Shader(c)
                if matches!(c.stage(), ShaderStage::Geometry | ShaderStage::Vertex) =>
            {
                c.get()?
            }
            _ => {
                return Err(ExecError::WrongKind {
                    op,
                    id: shader,
                    expected: "geometry or vertex shader",
                });
            }
        };
        let layout =
            vmmate_dxbc::msl::gs::SoLayout::new(entries, strides, rasterize).map_err(|e| {
                ExecError::Shader {
                    id,
                    msg: format!("stream output: {e}"),
                }
            })?;
        let index = (self.shaders.alloc_index(), self.shaders.alloc_index());
        let so = crate::shader::StreamOutput::new(index, sh, layout)
            .map_err(|msg| ExecError::Shader { id, msg })?;
        self.objects.insert(id, Object::StreamOutput(Arc::new(so)));
        Ok(())
    }

    /// Before an appending stream-output draw into several targets: their filled sizes
    /// at the draw's start must be known (the shader places each reservation in every
    /// target from them), so sizes only the GPU knows (an earlier appending draw) are
    /// read after that work completed. Rare: one target needs none of this (its counter
    /// is the position), and fixed-output geometry shaders place on the CPU.
    fn so_starts(&mut self, op: u16) -> Result<(), ExecError> {
        let Some(so) = self.bind.so.clone() else {
            return Ok(());
        };
        let mut used = 0u32;
        for b in so.layout.slots() {
            used |= 1 << b;
        }
        let targets: Vec<Arc<bind::Buf>> = (0..4)
            .filter(|b| used & (1 << b) != 0)
            .filter_map(|b| self.bind.so_targets[b].clone())
            .collect();
        let unknown = |t: &Arc<bind::Buf>| t.so.lock().is_ok_and(|f| f.bytes.is_none());
        if targets.len() < 2 || !targets.iter().any(unknown) {
            return Ok(());
        }
        self.sync(op, crate::SyncCause::StreamOut)?;
        for t in &targets {
            if let Ok(mut f) = t.so.lock()
                && f.bytes.is_none()
            {
                let mut w = [0u8; 4];
                if let Some(c) = &f.counter {
                    c.read(0, &mut w).map_err(|_| ExecError::OutOfRange {
                        op,
                        what: "stream output counter",
                        slot: 0,
                    })?;
                }
                f.bytes = Some(u64::from(u32::from_le_bytes(w)).min(t.len) as u32);
                f.counter = None;
            }
        }
        Ok(())
    }

    /// Ext::ReadStreamOutputStatistics: the stream-output statistics words to the heap
    /// at `offset` after the work before completed (a sync: producers ask only after such
    /// draws, at query boundaries).
    pub(crate) fn read_so_statistics(
        &mut self,
        op: u16,
        heap: &mut crate::Heap<'_>,
        offset: u64,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        self.sync(op, crate::SyncCause::StreamOut)?;
        let mut w = [0u8; 8];
        self.so_stats
            .read(0, &mut w)
            .map_err(|msg| ExecError::Metal { op, msg })?;
        let Some(mut bytes) = heap.bytes_mut() else {
            return Err(ExecError::Unsupported {
                op,
                what: "readback into a read-only upload heap",
            });
        };
        let start = usize::try_from(offset).map_err(|_| bad("statistics offset"))?;
        let out = start
            .checked_add(8)
            .and_then(|end| bytes.get_mut(start..end))
            .ok_or(bad("statistics offset outside the upload heap"))?;
        out.copy_from_slice(&w);
        Ok(())
    }

    /// Ext::DrawAuto: draws the vertices stream output put in vertex buffer 0. A filled
    /// size only the GPU knows (appending geometry shaders) is read after the GPU work
    /// before it completed (rare: DrawAuto after a variable-output stream-output draw).
    pub(crate) fn draw_auto(&mut self, op: u16) -> Result<(), ExecError> {
        if self.pass.as_ref().is_some_and(|p| p.failed) {
            return Ok(());
        }
        let Some(vb) = self.bind.vbs[0].as_ref() else {
            return Ok(()); // D3D: nothing bound, nothing drawn
        };
        let (buf, stride, offset) = (vb.buffer.clone(), vb.stride, vb.offset);
        let known = buf.so.lock().ok().and_then(|f| f.bytes);
        let filled = match known {
            Some(b) => b,
            None => {
                let counter = buf.so.lock().ok().and_then(|f| f.counter.clone());
                let Some(c) = counter else {
                    return Ok(());
                };
                self.sync(op, crate::SyncCause::StreamOut)?;
                let mut w = [0u8; 4];
                c.read(0, &mut w).map_err(|_| ExecError::OutOfRange {
                    op,
                    what: "stream output counter",
                    slot: 0,
                })?;
                u32::from_le_bytes(w)
            }
        };
        let filled = u64::from(filled).min(buf.len);
        if stride == 0 {
            return Ok(());
        }
        let count = filled.saturating_sub(u64::from(offset)) / u64::from(stride);
        let range = bind::Range::Vertices {
            start: 0,
            count: count.min(u64::from(u32::MAX)) as u32,
        };
        self.draw(op, range, (0, 1), 0)
    }

    /// Ext::SetStreamOutputTargets: the targets; an offset other than `u32::MAX` sets
    /// where the next write to that target goes.
    pub(crate) fn set_so_targets(
        &mut self,
        op: u16,
        buffers: [u32; 4],
        offsets: [u32; 4],
    ) -> Result<(), ExecError> {
        let mut targets: [Option<Arc<bind::Buf>>; 4] = [const { None }; 4];
        for (b, &id) in buffers.iter().enumerate() {
            if id == 0 {
                continue;
            }
            let t = self.buffer(op, id)?;
            // written by the GPU in place: never renamed under a binding
            t.pinned.store(true, std::sync::atomic::Ordering::Relaxed);
            if offsets[b] != u32::MAX
                && let Ok(mut f) = t.so.lock()
            {
                // past the end: nothing fits (D3D writes nothing), and no position the
                // shaders compute from it can leave the buffer
                f.bytes = Some(u64::from(offsets[b]).min(t.len) as u32);
                f.counter = None;
            }
            targets[b] = Some(t);
        }
        self.bind.so_targets = targets;
        Ok(())
    }

    /// Buffers a draw makes the CPU read: the index buffer (indexed draws) and bound
    /// constant buffers, when GPU writes to them may be pending (rare: only UAV-written
    /// or blit-updated buffers have any).
    fn cpu_read_buffers(&self, range: bind::Range) -> Vec<Arc<bind::Buf>> {
        let pending = |b: &Arc<bind::Buf>| b.last_gpu_write_for_read() > self.completed;
        let mut out = Vec::new();
        if let (bind::Range::Indexed { .. }, Some(ib)) = (range, &self.bind.ib)
            && pending(&ib.buffer)
        {
            out.push(ib.buffer.clone());
        }
        for cbs in &self.bind.cbs {
            for cb in cbs {
                if let bind::Cb::Buffer(b, _, _) = cb
                    && pending(b)
                {
                    out.push(b.clone());
                }
            }
        }
        // vertex buffers with a stride Metal cannot fetch: the CPU repacks them
        // (`Bindings::prepare`)
        if self.bind.dynamic_strides {
            for vb in self.bind.vbs.iter().flatten() {
                if bind::needs_restride(vb.stride) && pending(&vb.buffer) {
                    out.push(vb.buffer.clone());
                }
            }
        }
        out
    }

    /// Protocol 1.4 `BufferMemory`: buffer `id`'s contents now live in the producer's
    /// memory at `addr` (`len` bytes, page multiples): one no-copy MTLBuffer per region
    /// (kept while the buffer lives; a D3D11 dynamic buffer cycles through a few), swapped
    /// in like a rename (nothing copied). A buffer with views (they alias its MTLBuffer)
    /// gets the region's bytes by an ordered blit instead.
    pub(crate) fn buffer_memory(
        &mut self,
        op: u16,
        id: u32,
        addr: u64,
        len: u64,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let b = self.buffer(op, id)?;
        if len < b.len {
            return Err(ExecError::BadValue {
                op,
                what: "buffer memory shorter than the buffer",
            });
        }
        let new = match self.memory.get(&addr) {
            Some((owner, m)) if *owner == id && m.len == b.len => m.clone(),
            _ => {
                let size = usize::try_from(len).map_err(|_| ExecError::BadValue {
                    op,
                    what: "buffer memory size",
                })?;
                // SAFETY: protocol contract (`Ext::BufferMemory`): `addr..addr + len` is
                // producer memory in this process, page-aligned (decoder), kept alive until
                // a fence after the buffer's destruction completed; command buffers that
                // read it complete before that fence.
                let mtl = match unsafe { self.device.new_buffer_no_copy(addr as *mut u8, size) } {
                    Ok(b) => b,
                    Err(m) => {
                        // nothing changed: the buffer keeps its previous memory (startup-compile.md)
                        self.stats.memory_nocopy_failed += 1;
                        static LOGGED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            let last = self.memory.get(&addr).map(|(owner, m)| (*owner, m.len));
                            eprintln!(
                                "vmmate-gpu: newBufferWithBytesNoCopy refused {len} bytes at {addr:#x} for \
                                 buffer {id} (last recorded there: {last:?}); it keeps its previous memory"
                            );
                        }
                        return Err(metal(m));
                    }
                };
                let m = Arc::new(bind::Buf::new_external(mtl, b.len, b.stride));
                self.memory.insert(addr, (id, m.clone()));
                m
            }
        };
        if Arc::ptr_eq(&new, &b) {
            return Ok(());
        }
        self.stats.memory_switches += 1;
        if b.is_pinned() {
            let serial = self.encoding_serial();
            self.note_break(crate::tbdr::BreakCause::UploadBlit);
            self.command_buffer_tracked()
                .blit()
                .copy_buffer(&new.buffer, 0, &b.buffer, 0, b.len as usize)
                .map_err(metal)?;
            b.gpu_writes(serial);
            return Ok(());
        }
        self.buffer_moved(id, &b, &new);
        Ok(())
    }

    /// Buffer `id` now lives in `new` (renamed, grown or moved to producer memory): the
    /// object table and every binding of `old` follow it, root tables holding it are dropped.
    fn buffer_moved(&mut self, id: u32, old: &Arc<bind::Buf>, new: &Arc<bind::Buf>) {
        // the same D3D12 resource: an upload heap stays one (its Va12 is not sent again)
        if old.is_gpu_read_only() {
            new.set_gpu_read_only();
        }
        if old.is_cb_slab() {
            new.set_cb_slab();
        }
        self.objects.insert(id, Object::Buffer(new.clone()));
        self.bind.replace_buffer(old, new);
        self.cs_replace_buffer(old, new);
        self.roots_replace_saved(old, new);
        self.root_buffer_moved(id);
        self.n12_buffer_moved(id);
    }

    /// CB-PAD (`VMMATE_GPU_CB_GROW`, default on, `0` off): constant buffers sent as a padded
    /// copy since the last command (`bind::want_grow`) are copied once into a buffer of the
    /// size the shader reads, zeros past their D3D length (`Buf::cap`), and take their place
    /// like a rename (`buffer_moved`; the old one retired after the commands encoded so far),
    /// so later binds use the buffer itself. Buffers that cannot move (views, placement
    /// heaps, producer memory, no object id) keep the padded copy; so do those with GPU writes
    /// pending until a later padded send (their CPU contents would be stale).
    pub(crate) fn grow_pending(&mut self) {
        if !self.bind.cb_grow.is_empty() || !self.compute.cb_grow.is_empty() {
            self.grow_cbs();
        }
    }

    fn grow_cbs(&mut self) {
        let mut grow = std::mem::take(&mut self.bind.cb_grow);
        for (b, cap) in std::mem::take(&mut self.compute.cb_grow) {
            match grow.iter_mut().find(|(x, _)| Arc::ptr_eq(x, &b)) {
                Some(g) => g.1 = g.1.max(cap),
                None => grow.push((b, cap)),
            }
        }
        for (b, cap) in grow {
            if !b.growable() || b.cap >= cap || b.last_gpu_write() > self.completed {
                continue;
            }
            let id = self.objects.iter().find_map(|(id, o)| {
                matches!(o, Object::Buffer(x) if Arc::ptr_eq(x, &b)).then_some(*id)
            });
            let (Some(id), Ok(len), Ok(size)) = (id, usize::try_from(b.len), usize::try_from(cap))
            else {
                b.refuse_grow();
                continue;
            };
            self.retire();
            self.pool.collect(self.release_serial());
            let grown = self.pool.take(&self.device, size).and_then(|n| {
                n.copy_from(&b.buffer, len)?;
                n.zero(len, size - len)?;
                Ok(n)
            });
            let Ok(grown) = grown else {
                b.refuse_grow();
                continue;
            };
            let new = Arc::new(bind::Buf::new_grown(grown, b.len, cap, b.stride));
            if b.is_cpu_read() {
                new.mark_cpu_read();
            }
            self.buffer_moved(id, &b, &new);
            self.pool.retire_buf(self.encoding_serial(), b);
            self.stats.cb_grows += 1;
        }
    }

    /// Zero-copy uploads are on (`VMMATE_EXEC_UPLOAD_ZC`; off for good after a GPU hang or
    /// once GPU work was given up on).
    pub(crate) fn zc_on(&self) -> bool {
        self.zc && !self.fences.as_ref().is_some_and(|f| f.timed_out())
    }

    /// Upload-heap payloads a command reads on the CPU are read in place, not copied out first
    /// (G13, [`crate::trust_inproc`]): the producer is in this process. The bytes are read during
    /// the command, before the fence after it can complete, so the producer cannot reuse the range
    /// meanwhile, even after a removal (a fence is reported only once its work ended).
    pub(crate) fn heap_trusted(&self) -> bool {
        !self.foreign_producer && crate::trust_inproc()
    }

    /// The upload heap as a no-copy MTLBuffer, made once per mapping; `None` (for good)
    /// when the mapping is not page-aligned, read-only or Metal refuses it.
    fn heap_buffer(&mut self, heap: &[u8]) -> Option<vmmate_metal::Buffer> {
        let (base, len) = (heap.as_ptr() as usize, heap.len());
        if let Some((b, l, buf)) = &self.heap_wrap
            && (*b, *l) == (base, len)
        {
            return Some(buf.clone());
        }
        if self.zc_wrap_failed || !self.heap_writable {
            return None;
        }
        // SAFETY: plain sysconf query.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0);
        let wrap =
            if page == 0 || len == 0 || !base.is_multiple_of(page) || !len.is_multiple_of(page) {
                None
            } else {
                // SAFETY: `heap` is the producer's read-write upload-heap mapping (attach
                // contract: valid until detach), page-aligned (checked); detach waits for every
                // command buffer that read it (`Executor::shutdown_fences`, `heap_read_serial`),
                // and command buffers retain the wrap while they run.
                unsafe { self.device.new_buffer_no_copy(base as *mut u8, len) }.ok()
            };
        match wrap {
            Some(buf) => {
                self.heap_wrap = Some((base, len, buf.clone()));
                Some(buf)
            }
            None => {
                self.zc_wrap_failed = true;
                self.stats.zc_wrap_failures += 1;
                None
            }
        }
    }

    /// The upload ring past its in-flight budget (`ring::budget`): wait for the oldest
    /// serial its memory waits on, before the draw's encoder opens (a draw or update past
    /// it in mid-pass only grows the ring: the cap is soft inside a draw).
    fn upload_ring_budget(&mut self, op: u16) -> Result<(), ExecError> {
        let budget = crate::ring::budget();
        if self.bind.ring.in_flight_bytes() <= budget {
            return Ok(());
        }
        self.retire();
        self.bind.ring.collect(self.completed);
        if self.bind.ring.in_flight_bytes() > budget
            && let Some(oldest) = self.bind.ring.oldest_in_flight()
        {
            if self.encoder_open() {
                self.note_break(crate::tbdr::BreakCause::Commit);
                self.end_encoder();
            }
            // a GPU that does not get there in time (or hung) does not fail the draw: the
            // cap is soft and the ring grows past it
            if self.wait_serial(op, oldest).is_err() {
                self.stats.upload_ring_wait_timeouts += 1;
            }
            self.bind.ring.collect(self.completed);
            self.stats.upload_ring_waits += 1;
        }
        Ok(())
    }

    /// CPU writes into shared memory must not race GPU work that reads it.
    /// Writes `src` at `offset` of buffer `id`. A buffer's CPU-visible contents are
    /// current unless the GPU wrote it (`bind::Buf` docs). With GPU work pending:
    /// - a plain buffer is renamed (copy-on-write): a fresh MTLBuffer gets the old
    ///   contents plus the update and replaces the old one in the object table and every
    ///   binding; commands already encoded keep reading the old buffer, which their
    ///   command buffer retains;
    /// - a buffer with views (they alias its MTLBuffer), over producer memory (external)
    ///   or with GPU writes pending (its CPU contents are stale) gets the bytes through a staging buffer and a blit
    ///   ordered with the surrounding work.
    pub(crate) fn update_buffer(
        &mut self,
        op: u16,
        id: u32,
        b: &Arc<bind::Buf>,
        offset: usize,
        src: &[u8],
    ) -> Result<(), ExecError> {
        self.update_buffer_from(op, id, b, offset, src, None)
    }

    /// [`Executor::update_buffer`] whose bytes `src` also lie at `heap.1` of the wrapped
    /// upload heap `heap.0` (`VMMATE_EXEC_UPLOAD_ZC`): a blit may read them there, in place
    /// (the producer keeps the range until the fence after this command completed).
    /// With zero-copy on, a partial update of a big buffer nothing reads on the CPU is
    /// also a blit, instead of a rename that copies the untouched bytes
    /// (`upload::plan_busy_update`).
    pub(crate) fn update_buffer_from(
        &mut self,
        op: u16,
        id: u32,
        b: &Arc<bind::Buf>,
        offset: usize,
        src: &[u8],
        heap: Option<(vmmate_metal::Buffer, usize)>,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        self.stats.update_bytes += src.len() as u64;
        // (a rename rebinds every slot itself; this covers the in-place paths)
        self.bind.buffer_updated(b);
        if !self.gpu_busy() {
            b.touch();
            self.stats.update_cpu_copy_bytes += src.len() as u64;
            vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, src.len() as u64);
            vmmate_bstats::unix::add(vmmate_bstats::col::COPY_UPDATE_BYTES, src.len() as u64);
            return b.buffer.write(offset, src).map_err(metal);
        }
        let len = usize::try_from(b.len).map_err(|_| metal("buffer size".into()))?;
        let zc = self.zc_on();
        // External buffers (`BufferMemory`) are the producer's memory: renaming one would
        // leave the app writing memory the GPU no longer reads (and a readback the app
        // maps would never see the copy), so they are updated like pinned ones.
        let ordered = b.is_pinned() || b.external || b.last_gpu_write() > self.completed;
        let plan = if ordered || !zc {
            None
        } else {
            let pass_open = self.encoder_open();
            vmmate_gpucmd::upload::plan_busy_update(
                len,
                offset,
                src.len(),
                pass_open,
                b.is_cpu_read(),
            )
        };
        let blit = ordered
            || plan
                .as_ref()
                .is_some_and(|p| p.how == vmmate_gpucmd::upload::Busy::Blit);
        if blit {
            if offset
                .checked_add(src.len())
                .is_none_or(|e| e as u64 > b.len)
            {
                return Err(ExecError::BadValue {
                    op,
                    what: "buffer update range",
                });
            }
            let heap = heap.filter(|(_, at)| {
                zc && vmmate_gpucmd::upload::blit_aligned(*at, offset, src.len())
            });
            // (before the serial is read: a budget wait commits the batch)
            if heap.is_none() && self.bind.upload_ring && !self.encoder_open() {
                self.upload_ring_budget(op)?;
            }
            if heap.is_none() {
                vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, src.len() as u64);
                vmmate_bstats::unix::add(vmmate_bstats::col::COPY_UPDATE_BYTES, src.len() as u64);
            }
            let serial = self.encoding_serial();
            if let Some((wrap, at)) = heap {
                self.note_break(crate::tbdr::BreakCause::UploadBlit);
                self.command_buffer_tracked()
                    .blit()
                    .copy_buffer(&wrap, at, &b.buffer, offset, src.len())
                    .map_err(metal)?;
                self.heap_read_serial = serial;
                self.stats.zc_heap_blits += 1;
                self.stats.zc_heap_blit_bytes += src.len() as u64;
            } else {
                let (staging, at) = if self.bind.upload_ring {
                    self.bind
                        .ring
                        .upload_aligned(
                            &self.device,
                            src,
                            crate::ring::DATA_ALIGN,
                            serial,
                            self.completed,
                        )
                        .map_err(metal)?
                } else {
                    (self.pool.with_bytes(&self.device, src).map_err(metal)?, 0)
                };
                self.stats.update_cpu_copy_bytes += src.len() as u64;
                self.note_break(crate::tbdr::BreakCause::UploadBlit);
                self.command_buffer_tracked()
                    .blit()
                    .copy_buffer(&staging, at, &b.buffer, offset, src.len())
                    .map_err(metal)?;
                if !self.bind.upload_ring {
                    self.pool.retire_raw(serial, staging);
                }
            }
            b.gpu_writes(serial);
            if ordered {
                self.stats.blit_buffer_updates += 1;
            } else {
                self.stats.zc_partial_blits += 1;
            }
            return Ok(());
        }
        // Renamed into a recycled buffer when one is free (see `pool`).
        self.retire();
        self.pool.collect(self.release_serial());
        let cap = usize::try_from(b.cap).map_err(|_| metal("buffer size".into()))?;
        let buffer = self.pool.take(&self.device, cap).map_err(metal)?;
        match plan {
            // zero-copy on: only the bytes the update leaves (checked by the plan)
            Some(p) => {
                // SAFETY: a live shared-storage MTLBuffer of `len` bytes; its CPU contents
                // are current (no GPU write pending: `ordered` above) and only this thread
                // writes it on the CPU.
                let old = unsafe { std::slice::from_raw_parts(b.buffer.contents(), len) };
                for r in p.untouched.iter().filter(|r| !r.is_empty()) {
                    buffer.write(r.start, &old[r.clone()]).map_err(metal)?;
                }
                self.stats.update_cpu_copy_bytes += p.untouched_bytes() as u64;
                vmmate_bstats::unix::add(
                    vmmate_bstats::col::COPY_BYTES,
                    p.untouched_bytes() as u64,
                );
                vmmate_bstats::unix::add(
                    vmmate_bstats::col::COPY_RENAME_BYTES,
                    p.untouched_bytes() as u64,
                );
            }
            None if offset != 0 || src.len() != len => {
                buffer.copy_from(&b.buffer, len).map_err(metal)?;
                self.stats.update_cpu_copy_bytes += len as u64;
                vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, len as u64);
                vmmate_bstats::unix::add(vmmate_bstats::col::COPY_RENAME_BYTES, len as u64);
            }
            None => {}
        }
        buffer.write(offset, src).map_err(metal)?;
        self.stats.update_cpu_copy_bytes += src.len() as u64;
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, src.len() as u64);
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_UPDATE_BYTES, src.len() as u64);
        // a grown constant buffer (CB-PAD): zeros past its D3D length
        if cap > len {
            buffer.zero(len, cap - len).map_err(metal)?;
        }
        let new = Arc::new(bind::Buf::new_grown(buffer, b.len, b.cap, b.stride));
        if b.is_cpu_read() {
            new.mark_cpu_read();
        }
        self.buffer_moved(id, b, &new);
        self.pool.retire_buf(self.encoding_serial(), b.clone());
        self.stats.renamed_buffers += 1;
        Ok(())
    }

    /// Protocol 1.12 `CreateHeap`: a hazard-tracked Metal placement heap, shared storage for
    /// buffers (the executor reads buffer contents on the CPU: index scans, repacks) and
    /// private for textures. When Metal cannot make it the id still names a heap, without
    /// memory: resources placed in it get their own storage.
    pub(crate) fn create_heap(
        &mut self,
        op: u16,
        id: u32,
        size: u64,
        textures: bool,
    ) -> Result<(), ExecError> {
        self.fresh(op, id)?;
        let storage = if textures {
            StorageMode::Private
        } else {
            StorageMode::Shared
        };
        // `placed_heaps` (`VMMATE_PLACED_HEAPS`): 0 none (the default: every resource its own
        // storage, as before 1.12), 1 texture heaps only, 2 buffer and texture heaps. Off by
        // default until measured on an idle machine: Godot cold launches lost frame rate
        // with heaps (d3d12.md 12.5: hazards are tracked per heap, and aliased buffers make
        // every CPU reader of one wait for any GPU write to the heap).
        let on = self.placed_heaps == 2 || (self.placed_heaps == 1 && textures);
        let budget = self.heap_budget.clone();
        // Past the stream's caps (`HeapBudget`: live heaps and bytes) a heap gets no memory.
        let heap = usize::try_from(size)
            .ok()
            .filter(|&s| on && s as u64 <= MAX_HEAP_BYTES)
            .ok_or_else(|| "heap size".to_string())
            .and_then(|s| {
                if budget.reserve(size) {
                    Ok(s)
                } else {
                    Err(format!("over the stream's heap budget {:?}", budget.live()))
                }
            })
            .and_then(|s| {
                // texture heaps also hold reserved textures' tiles (`tiled`) while those are on
                // (a plain placement heap when Metal refuses the sparse-compatible one)
                if textures && crate::tiled::supported(&self.device) {
                    self.device
                        .new_tile_heap(s, vmmate_metal::SparsePage::K64)
                        .or_else(|_| self.device.new_placement_heap(s, storage))
                } else {
                    self.device.new_placement_heap(s, storage)
                }
                .inspect_err(|_| {
                    budget.release(size);
                })
            });
        let heap = match heap {
            Ok(h) => Some(Arc::new(bind::PlacedHeap::new(h, textures, budget, size))),
            Err(e) => {
                static SEEN: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SEEN.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("vmmate-gpu: placement heap of {size} bytes: {e} (no aliasing)");
                }
                None
            }
        };
        self.stats.placement_heaps += u64::from(heap.is_some());
        self.objects.insert(id, Object::Heap(heap));
        self.n12_placed(id);
        Ok(())
    }

    /// The placement (protocol 1.12 `Place`) for resource `id`, if one names it and its heap
    /// holds that kind of resource: (heap, offset, reserved bytes). A stale one goes.
    pub(crate) fn take_placement(
        &mut self,
        id: u32,
        textures: bool,
    ) -> Option<(Arc<bind::PlacedHeap>, usize, u64)> {
        let (res, heap, offset, size) = self.placement.take()?;
        if res != id {
            return None;
        }
        let Some(Object::Heap(Some(h))) = self.objects.get(&heap) else {
            return None;
        };
        (h.textures == textures)
            .then(|| Some((h.clone(), usize::try_from(offset).ok()?, size)))
            .flatten()
    }

    /// A resource meant for a heap that did not fit it (Metal's size or alignment): it gets
    /// storage of its own (counted; logged once).
    fn unplaced(&mut self, why: &str) {
        self.stats.unplaced_resources += 1;
        static SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SEEN.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("vmmate-gpu: placed resource gets its own storage: {why}");
        }
    }

    /// A small texture placed at 4 KiB (VMMATE_D3D12_NYI2) that Metal's size or alignment did
    /// not fit, so it gets storage of its own: one numbered line each for the first 64, then at
    /// every power of two, with the number placed so far, so a run's log counts them.
    fn small_unplaced(&mut self, offset: usize, reserved: u64, why: &str) {
        self.stats.small_unplaced += 1;
        let n = self.stats.small_unplaced;
        if n <= 64 || n.is_power_of_two() {
            eprintln!(
                "vmmate-gpu: 4 KiB placement {n} unplaced ({} placed): offset {offset} reserved {reserved}: {why}",
                self.stats.small_placed
            );
        }
    }

    /// `t` is the texture itself (never a view: `passes` tracks parents).
    /// Writes box `b` of `level`/`slice` (rows / 3D images `pitches` apart, in D3D's
    /// layout of DXGI format `dxgi`). With GPU work pending, or into GPU-only (depth)
    /// textures, the data goes through a staging buffer and a blit ordered with the
    /// surrounding draws (the open render pass is ended and resumes with Load at the next
    /// draw). Depth + stencil data is split into Metal's two aspects (see
    /// [`formats::DsLayout`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "the upload's subresource, box, data and pitches as the command decodes them"
    )]
    pub(crate) fn update_texture(
        &mut self,
        op: u16,
        t: &Texture,
        dxgi: u32,
        sub: (u32, u32),
        b: TexBox,
        data: &[u8],
        pitches: (usize, usize),
    ) -> Result<(), ExecError> {
        self.update_texture_from(op, t, dxgi, sub, b, data, pitches, None)
    }

    /// [`Executor::update_texture`] whose bytes `data` also lie at `heap.1` of the wrapped
    /// upload heap `heap.0` (`VMMATE_EXEC_UPLOAD_ZC`): a staged upload blits from there
    /// instead of copying into staging first.
    #[expect(
        clippy::too_many_arguments,
        reason = "update_texture's arguments plus the heap source, each used once"
    )]
    pub(crate) fn update_texture_from(
        &mut self,
        op: u16,
        t: &Texture,
        dxgi: u32,
        (level, slice): (u32, u32),
        b: TexBox,
        data: &[u8],
        pitches: (usize, usize),
        heap: Option<(vmmate_metal::Buffer, usize)>,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let bad = |what| ExecError::BadValue { op, what };
        let b = t.fit_box(level, b);
        t.check_box(level, slice, b)
            .map_err(|_| bad("texture box outside the subresource"))?;
        if t.format().has_stencil() {
            let layout = formats::DsLayout::of(dxgi)
                .ok_or(ExecError::UnsupportedFormat { op, format: dxgi })?;
            let need = image_len(layout.bytes(), b.1, pitches.0, pitches.1).map_err(metal)?;
            let src = data
                .get(..need)
                .ok_or(bad("update data shorter than the box"))?;
            let (w, h, d) = b.1;
            let n = (w * h * d) as usize;
            let (mut depth, mut stencil) = (Vec::with_capacity(n * 4), Vec::with_capacity(n));
            for z in 0..d as usize {
                for y in 0..h as usize {
                    let row = z * pitches.1 + y * pitches.0;
                    for px in src[row..row + w as usize * layout.bytes()].chunks(layout.bytes()) {
                        let (z, s) = layout.unpack(px);
                        depth.extend_from_slice(&z.to_le_bytes());
                        stencil.push(s);
                    }
                }
            }
            self.stats.update_bytes += need as u64;
            // the split into planes, then its copy into staging
            self.stats.update_cpu_copy_bytes += 2 * (depth.len() + stencil.len()) as u64;
            let ((dbuf, d_at), (sbuf, s_at)) = if self.zc_on() {
                // (no MTLBuffer per update: the ring, 16-aligned like every staging)
                if !self.encoder_open() {
                    self.upload_ring_budget(op)?;
                }
                let (serial, done) = (self.encoding_serial(), self.completed);
                let ring = &mut self.bind.ring;
                let d = ring.upload_aligned(
                    &self.device,
                    &depth,
                    crate::ring::DATA_ALIGN,
                    serial,
                    done,
                );
                let s = ring.upload_aligned(
                    &self.device,
                    &stencil,
                    crate::ring::DATA_ALIGN,
                    serial,
                    done,
                );
                (d.map_err(metal)?, s.map_err(metal)?)
            } else {
                (
                    (self.device.new_buffer_with_bytes(&depth).map_err(metal)?, 0),
                    (
                        self.device.new_buffer_with_bytes(&stencil).map_err(metal)?,
                        0,
                    ),
                )
            };
            let (dp, sp) = (
                (w as usize * 4, (w * h) as usize * 4),
                (w as usize, (w * h) as usize),
            );
            let e = self.upload_blit(t);
            e.copy_buffer_to_aspect(&dbuf, d_at, dp, t, Aspect::Depth, (level, slice), b)
                .map_err(metal)?;
            e.copy_buffer_to_aspect(&sbuf, s_at, sp, t, Aspect::Stencil, (level, slice), b)
                .map_err(metal)?;
            self.stats.blit_uploads += 1;
            return Ok(());
        }
        if !self.gpu_busy() && t.storage() == StorageMode::Shared {
            let need = t.image_len(b.1, pitches.0, pitches.1).unwrap_or(data.len());
            self.stats.update_bytes += need.min(data.len()) as u64;
            self.stats.update_cpu_copy_bytes += need.min(data.len()) as u64;
            return t
                .upload_box(level, slice, b, data, pitches.0, pitches.1)
                .map_err(metal);
        }
        let need = t.image_len(b.1, pitches.0, pitches.1).map_err(metal)?;
        let bytes = data
            .get(..need)
            .ok_or(bad("update data shorter than the box"))?;
        self.stats.update_bytes += need as u64;
        if let Some((wrap, at)) =
            heap.filter(|(_, at)| self.zc_on() && at.is_multiple_of(crate::ring::DATA_ALIGN))
        {
            // in place: the heap range is 16-aligned (every texel and block size, checked
            // above) and rows are as the producer packed them, like staging
            let serial = self.encoding_serial();
            self.upload_blit(t)
                .copy_buffer_to_box(&wrap, at, pitches, t, level, slice, b)
                .map_err(metal)?;
            self.heap_read_serial = serial;
            self.stats.zc_heap_blits += 1;
            self.stats.zc_heap_blit_bytes += need as u64;
            self.stats.blit_uploads += 1;
            return Ok(());
        }
        self.stats.update_cpu_copy_bytes += need as u64;
        self.retire();
        if self.bind.upload_ring {
            if !self.encoder_open() {
                self.upload_ring_budget(op)?;
            }
            // (16-aligned: every texel and block size; the serial does not move while the
            // blit is encoded)
            let (staging, at) = self
                .bind
                .ring
                .upload_aligned(
                    &self.device,
                    bytes,
                    crate::ring::DATA_ALIGN,
                    self.encoding_serial(),
                    self.completed,
                )
                .map_err(metal)?;
            self.upload_blit(t)
                .copy_buffer_to_box(&staging, at, pitches, t, level, slice, b)
                .map_err(metal)?;
            self.stats.blit_uploads += 1;
            return Ok(());
        }
        self.pool.collect(self.release_serial());
        let staging = self.pool.with_bytes(&self.device, bytes).map_err(metal)?;
        self.upload_blit(t)
            .copy_buffer_to_box(&staging, 0, pitches, t, level, slice, b)
            .map_err(metal)?;
        self.pool.retire_raw(self.encoding_serial(), staging);
        self.stats.blit_uploads += 1;
        Ok(())
    }

    /// The texture `id` names, with its DXGI format.
    pub(crate) fn texture(&self, op: u16, id: u32) -> Result<(Arc<Texture>, u32), ExecError> {
        match self.object(op, id)? {
            Object::Texture(t, f) => Ok((t.clone(), *f)),
            _ => Err(ExecError::WrongKind {
                op,
                id,
                expected: "texture",
            }),
        }
    }

    /// Creates texture `id` (2D, 2D array, cube, 1D as 2D of height 1, 3D or
    /// multisampled) and uploads subresource 0 from `init` (rows / images `pitches`
    /// apart; 0 = tightly packed).
    pub(crate) fn create_texture(
        &mut self,
        op: u16,
        id: u32,
        t: NewTexture,
        init: Option<&[u8]>,
        pitches: (u32, u32),
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let unsupported = |what| ExecError::Unsupported { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        self.fresh(op, id)?;
        let (w, h, d) = t.size;
        let deep = t.ty == TextureType::D3;
        let dim_max = if deep { 2048 } else { MAX_TEXTURE_DIM };
        if w == 0 || h == 0 || d == 0 || w > dim_max || h > dim_max || d > dim_max {
            return Err(bad("texture size"));
        }
        let max = max_levels(w.max(d), h);
        let levels = match t.mip_levels {
            0 => max, // D3D: the full chain
            n if n <= max => n,
            _ => return Err(bad("mip levels")),
        };
        let multisampled = t.samples > 1;
        if multisampled && (t.ty != TextureType::D2 || levels != 1) {
            return Err(unsupported("multisampled arrays or mip chains"));
        }
        if multisampled && init.is_some() {
            return Err(bad("initial data for a multisampled texture"));
        }
        if multisampled && !self.device.supports_sample_count(t.samples) {
            return Err(unsupported("sample count (not supported by this GPU)"));
        }
        let mut format = formats::texture_format(t.format, t.bind_flags).ok_or(
            ExecError::UnsupportedFormat {
                op,
                format: t.format,
            },
        )?;
        // A TYPELESS R32G32 UAV texture (UE's 64-bit visibility buffers) is made RG32Uint where
        // ulong atomics run: Metal takes ShaderAtomic only on RG32Uint, and its float / sint
        // views are pixel-format views of the same size class (upgrade_texture)
        if t.format == formats::dxgi::R32G32_TYPELESS
            && t.bind_flags & crate::compute::BIND_UNORDERED_ACCESS != 0
            && self.atomic64()
        {
            format = PixelFormat::Rg32Uint;
        }
        // Depth and multisampled textures are GPU-only (Metal: no CPU access); depth
        // initial data goes through a staging blit (`update_texture`).
        let storage = if format.is_depth() || multisampled {
            StorageMode::Private
        } else {
            StorageMode::Shared
        };
        // No pixel-format-view usage yet: it disables lossless compression (measured: a
        // 1280x720 BGRA8 Present 0.84 -> 0.91 ms on M2). The first view that needs it
        // (another layout: typeless families; swizzles and sRGB twins need none) recreates
        // the texture with it (`upgrade_texture`).
        // Block-compressed and alpha-only formats cannot be render targets in Metal.
        let mut usage = if format.is_renderable() {
            TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET
        } else {
            TextureUsage::SHADER_READ
        };
        // UAVs are read-write textures (only those: shader-write usage may cost
        // compression, like pixel-format views).
        if t.bind_flags & crate::compute::BIND_UNORDERED_ACCESS != 0 {
            if multisampled || format.is_depth() || !format.is_renderable() {
                return Err(bad("unordered access on a depth or multisampled texture"));
            }
            usage = usage | TextureUsage::SHADER_WRITE;
            // InterlockedAdd & co. on RWTexture<uint/int> (typed UAV atomics); SM 6.6
            // InterlockedMax / Min on RWTexture<uint64_t> over RG32Uint, only where ulong
            // atomics run. Metal asserts (aborts the process) on ShaderAtomic with RG32Float
            // (probed 2026-11-03); a TYPELESS R32G32 parent is RG32Uint (above)
            if matches!(format, PixelFormat::R32Uint | PixelFormat::R32Sint)
                || (format == PixelFormat::Rg32Uint && self.atomic64())
            {
                usage = usage | TextureUsage::SHADER_ATOMIC;
            }
        }
        let desc = TextureDesc {
            ty: if multisampled {
                TextureType::D2Multisample
            } else {
                t.ty
            },
            format,
            width: w,
            height: h,
            depth: d,
            levels,
            slices: t.slices,
            samples: t.samples,
            usage,
            storage,
            cpu_optimized: t.cpu_written && storage == StorageMode::Shared,
        };
        // Placed in a heap (protocol 1.12): private storage, and every usage a view may need
        // up front (`upgrade_texture` would recreate it outside the heap).
        // A reserved texture (`tiled`): placement sparse, or full storage of its own.
        let mut placed = self.new_reserved(id, &desc);
        if let Some((h, offset, reserved)) = self.take_placement(id, true)
            && placed.is_none()
        {
            let mut pd = desc;
            pd.storage = StorageMode::Private;
            // VMMATE_TBDR_SPEC (every mode except 0/off): pixel-format views only for the
            // formats that can need them, so the rest keep lossless compression (`tbdr`)
            if !self.tbdr.spec.mode.lean_placed()
                || vmmate_gpucmd::tbdrspec::placed_needs_format_views(
                    t.format,
                    format.has_stencil(),
                )
                || !crate::views::lean_views()
                    && (formats::is_x8(t.format)
                        || pd.usage.contains(TextureUsage::RENDER_TARGET)
                        || pd.usage.contains(TextureUsage::SHADER_WRITE))
            {
                pd.usage = pd.usage | TextureUsage::PIXEL_FORMAT_VIEW;
            }
            // a 4 KiB placement (D3D12's small resources, VMMATE_D3D12_NYI2): off the 64 KiB
            // grid that every other placement keeps
            let small = offset % (64 << 10) != 0 || reserved % (64 << 10) != 0;
            let made = match self.device.heap_texture_size_and_align(&pd) {
                Ok(sa) if sa.size as u64 > reserved => {
                    Err(format!("texture takes {} of {reserved} bytes", sa.size))
                }
                Ok(_) => h.heap.new_texture(&self.device, &pd, offset),
                Err(e) => Err(e),
            };
            match made {
                Ok(tex) => {
                    self.stats.placed_resources += 1;
                    self.stats.small_placed += u64::from(small);
                    placed = Some(tex);
                }
                Err(e) => {
                    if small {
                        self.small_unplaced(offset, reserved, &e);
                    }
                    self.unplaced(&e);
                }
            }
        }
        let mut desc = desc;
        // `placed` covers both placement-sparse (`new_reserved`) and heap-placed textures.
        let make_lazy = placed.is_none()
            && self
                .tbdr
                .lazy_depth_should_create(vmmate_gpucmd::lazydepth::CreateCriteria {
                    dxgi_format: t.format,
                    samples: t.samples,
                    levels,
                    slices: t.slices,
                    has_init_data: init.is_some(),
                    non_default_usage: t.non_default_usage,
                    placed: false,
                    sparse: false,
                    n12_ready: self.n12_active(),
                    is_3d: deep,
                });
        if make_lazy {
            desc.format = PixelFormat::Depth32Float;
        }
        let tex = Arc::new(match placed {
            Some(tex) => tex,
            None if self.untracked => self.device.new_texture_ordered(&desc).map_err(metal)?,
            None => self.device.new_texture(&desc).map_err(metal)?,
        });
        if make_lazy {
            self.tbdr
                .lazy_depth_register(&tex, id, t.format, levels, t.slices);
        }
        if tex.is_sparse() {
            self.map_tail(id, &tex);
        }
        if let Some(bytes) = init {
            let bpp = formats::d3d_bytes_per_pixel(t.format, format);
            let row = match pitches.0 {
                0 => w.div_ceil(format.block_dim()) as usize * bpp,
                p => p as usize,
            };
            let image = match pitches.1 {
                0 => row * format.rows(h),
                p => p as usize,
            };
            let whole = ((0, 0, 0), (w, h, d));
            self.update_texture(op, &tex, t.format, (0, 0), whole, bytes, (row, image))?;
        }
        // `cpu_hot` counts only textures made here without a GPU-written bind flag (render
        // target, depth, UAV: the Metal usage cannot tell, every renderable format gets
        // RENDER_TARGET usage); imported IOSurface planes and shared textures never flip.
        if t.bind_flags & GPU_WRITTEN_BINDS == 0 {
            self.cpu_uploads.insert(id, 0);
        }
        if t.non_default_usage {
            self.tbdr.clear_elide_pin(&tex);
        }
        self.objects.insert(id, Object::Texture(tex, t.format));
        self.n12_texture(id);
        Ok(())
    }

    /// What `exec` does for every command before its own work: held clears and discards, the TBDR
    /// op note. A create run ahead by the compile lookahead (`lookahead::Ran`) gets this in order.
    pub(crate) fn exec_prologue(&mut self, cmd: Cmd<'_>) {
        let op = cmd.opcode();
        if self.tbdr.pg_on() {
            let texture = matches!(cmd, Cmd::UpdateSubresource { id, .. }
                if !matches!(self.objects.get(&id), Some(Object::Buffer(_))));
            self.tbdr.pg_core(&cmd, texture);
        }
        // Held clears (`passes`) wait only across commands that cannot see the cleared
        // textures (creates other than views, destroys, buffer updates); BeginPass folds
        // or flushes them itself.
        if !self.held_clears.is_empty()
            && !matches!(
                cmd,
                Cmd::ClearRenderTargetView { .. }
                    | Cmd::ClearDepthStencilView { .. }
                    | Cmd::BeginPass { .. }
                    | Cmd::CreateBuffer { .. }
                    | Cmd::CreateTexture2D { .. }
                    | Cmd::CreateShader { .. }
                    | Cmd::CreateInputLayout { .. }
                    | Cmd::CreateBlendState { .. }
                    | Cmd::CreateRasterizerState { .. }
                    | Cmd::CreateDepthStencilState { .. }
                    | Cmd::CreateSampler { .. }
                    | Cmd::Destroy { .. }
            )
            && !(matches!(cmd, Cmd::UpdateSubresource { id, .. }
                if matches!(self.objects.get(&id), Some(Object::Buffer(_))))
                && !self.held_placed())
            && !self.clears_may_pass(&cmd)
        {
            self.tbdr.note_flush(op);
            self.flush_clears_with(crate::tbdr::FlushClass::of_op(op));
        }
        if self.pass.is_none() && !matches!(cmd, Cmd::BeginPass { .. }) {
            self.tbdr.note_op(op);
        }
        if let Cmd::SetShaderResources {
            stage: ShaderStage::Compute,
            start_slot,
            views,
        } = cmd
        {
            let v: Vec<u32> = views.iter().collect();
            self.track_compute(false, start_slot, &v);
        }
        if self.held_clears.is_empty() {
            self.tbdr.clears_pinned = false;
        }
        if !self.tbdr.held_discards.is_empty()
            && !matches!(
                cmd,
                Cmd::ClearRenderTargetView { .. }
                    | Cmd::ClearDepthStencilView { .. }
                    | Cmd::BeginPass { .. }
                    | Cmd::CreateBuffer { .. }
                    | Cmd::CreateTexture2D { .. }
                    | Cmd::CreateShader { .. }
                    | Cmd::CreateInputLayout { .. }
                    | Cmd::CreateBlendState { .. }
                    | Cmd::CreateRasterizerState { .. }
                    | Cmd::CreateDepthStencilState { .. }
                    | Cmd::CreateSampler { .. }
                    | Cmd::Destroy { .. }
            )
            && !matches!(cmd, Cmd::UpdateSubresource { id, .. }
                if matches!(self.objects.get(&id), Some(Object::Buffer(_))))
        {
            if self.persist_pass && self.pass.is_some() {
                match cmd {
                    Cmd::SetState { .. }
                    | Cmd::SetDynamic { .. }
                    | Cmd::SetVertexBuffers { .. }
                    | Cmd::SetIndexBuffer { .. }
                    | Cmd::SetConstantBuffer { .. }
                    | Cmd::SetConstantBytes { .. }
                    | Cmd::SetSamplers { .. }
                    | Cmd::SetViewports { .. }
                    | Cmd::SetScissors { .. }
                    | Cmd::EndPass => {}
                    Cmd::SetShaderResources { views, .. } => {
                        let parents: Vec<Arc<Texture>> = views
                            .iter()
                            .filter_map(|v| self.parent_of(v).cloned())
                            .collect();
                        self.tbdr
                            .held_discards
                            .retain(|d| !parents.iter().any(|p| Arc::ptr_eq(&d.parent, p)));
                    }
                    Cmd::Draw { .. } | Cmd::DrawIndexed { .. } => {
                        if self.heaps.any_graphics_bound() {
                            self.tbdr.held_discards.clear();
                        } else {
                            let pass = self.pass.as_ref();
                            let uavs = &self.tbdr.ps_uavs;
                            self.tbdr.held_discards.retain(|d| {
                                !d.parent.is_placed()
                                    && !d.parent.is_sparse()
                                    && !uavs.iter().flatten().any(|u| Arc::ptr_eq(&d.parent, u))
                                    && !pass.is_some_and(|p| {
                                        p.parents[..p.count]
                                            .iter()
                                            .chain(std::iter::once(&p.depth_parent))
                                            .flatten()
                                            .any(|a| Arc::ptr_eq(&d.parent, a))
                                    })
                            });
                        }
                    }
                    _ => self.tbdr.held_discards.clear(),
                }
            } else {
                self.tbdr.held_discards.clear();
            }
        }
    }

    /// A shader, input layout, blend, rasterizer or depth-stencil state create (`exec`'s, and the
    /// compile lookahead's ahead of it, `VMMATE_CREATE_AHEAD=1`).
    pub(crate) fn create_state(&mut self, cmd: Cmd<'_>, heap: &[u8]) -> Result<(), ExecError> {
        let op = cmd.opcode();
        let bad = |what| ExecError::BadValue { op, what };
        let unsupported = |what| ExecError::Unsupported { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let heap_err = || bad("data range outside the upload heap");
        match cmd {
            Cmd::CreateShader { id, stage, dxbc } => {
                self.fresh(op, id)?;
                if stage != ShaderStage::Compute {
                    stage_index(op, stage)?;
                }
                let bytes = dxbc.resolve(heap).ok_or_else(heap_err)?;
                let c = self.shaders.create(id, stage, bytes)?;
                if stage == ShaderStage::Compute && !crate::shader::is_dxil_code(bytes) {
                    // the first DXBC compute shader: the AIR self-test, off this thread
                    crate::air::start_selftest(&self.device);
                }
                // translated or not: a prewarm job that needs it waits for it on its worker
                self.shader_created(&c);
                let triple = self.pairing.as_mut().and_then(|p| match stage {
                    ShaderStage::Vertex => p.vertex(
                        id,
                        c.handle().sref,
                        c.try_get().map(|s| !s.inputs.is_empty()),
                    ),
                    ShaderStage::Pixel => p.pixel(id),
                    _ => None,
                });
                self.objects.insert(id, Object::Shader(c));
                if let Some(t) = triple {
                    self.guess(t);
                }
            }
            Cmd::CreateInputLayout {
                id,
                elements,
                signature,
            } => {
                self.fresh(op, id)?;
                let mut desc = Vec::with_capacity(elements.len());
                let mut next = [0u32; pipeline::VERTEX_SLOTS];
                for e in elements.iter() {
                    let semantic = std::str::from_utf8(e.semantic)
                        .ok()
                        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
                        .ok_or(bad("semantic name"))?;
                    let (_, size) = formats::vertex_format(e.format)
                        .ok_or(unsupported("input element format"))?;
                    let slot = e.input_slot as usize; // < 16, checked by the decoder
                    let offset = match e.aligned_byte_offset {
                        u32::MAX => next[slot], // D3D11_APPEND_ALIGNED_ELEMENT
                        o => o,
                    };
                    if offset > 2048 {
                        return Err(bad("input element offset"));
                    }
                    next[slot] = offset + size;
                    desc.push(vmmate_gpucmd::manifest::Element {
                        semantic: semantic.to_ascii_uppercase(),
                        index: e.semantic_index,
                        format: e.format,
                        slot: e.input_slot as u8,
                        offset,
                        step: if e.per_instance {
                            e.instance_step_rate.max(1)
                        } else {
                            0
                        },
                    });
                }
                let layout = self
                    .input_layout(desc)
                    .ok_or(unsupported("input element format"))?;
                let triple = self.pairing.as_mut().and_then(|p| {
                    let sig = signature.resolve(heap)?;
                    p.layout(id, vmmate_gpucmd::manifest::ShaderRef::of(sig))
                });
                self.objects.insert(id, Object::InputLayout(layout));
                if let Some(t) = triple {
                    self.guess(t);
                }
            }
            Cmd::CreateBlendState { id, desc } => {
                self.fresh(op, id)?;
                let mut b = BlendState {
                    alpha_to_coverage: desc.alpha_to_coverage,
                    ..Default::default()
                };
                // Without IndependentBlendEnable every target uses RenderTarget[0].
                let first = formats::blend(&desc.targets[0]).map_err(bad)?;
                for (i, t) in b.targets.iter_mut().enumerate() {
                    *t = match desc.independent_blend {
                        true => formats::blend(&desc.targets[i]).map_err(bad)?,
                        false => first,
                    };
                }
                self.objects.insert(id, Object::Blend(Box::new(b)));
            }
            Cmd::CreateRasterizerState { id, desc } => {
                self.fresh(op, id)?;
                let r = formats::rasterizer(&desc).map_err(bad)?;
                self.objects.insert(id, Object::Rasterizer(r));
            }
            Cmd::CreateDepthStencilState { id, desc } => {
                self.fresh(op, id)?;
                let d = formats::depth_stencil(&desc).map_err(bad)?;
                let s = self.device.new_depth_stencil_state(&d).map_err(metal)?;
                self.objects.insert(id, Object::DepthStencil(Arc::new(s)));
            }
            _ => return Err(unsupported("not a state create")),
        }
        Ok(())
    }

    /// One command. Returns a fence value to signal once it has been executed.
    pub(crate) fn exec(
        &mut self,
        cmd: Cmd<'_>,
        heap: &[u8],
        sink: &mut dyn crate::Sink,
    ) -> Result<Option<u64>, ExecError> {
        let op = cmd.opcode();
        let bad = |what| ExecError::BadValue { op, what };
        let unsupported = |what| ExecError::Unsupported { op, what };
        let metal = |msg| ExecError::Metal { op, msg };
        let heap_err = || bad("data range outside the upload heap");
        self.grow_pending();
        self.exec_prologue(cmd);
        match cmd {
            Cmd::CreateBuffer { id, desc, init } => {
                self.fresh(op, id)?;
                // VMMATE_GPU_PROGRESS (default on): what the D3D12 front end accepts (2 GiB) and the device
                // can make. Off: a larger D3D12 buffer has no storage and reads zeros.
                let big = crate::cbbudget::progress_on()
                    && desc.size <= 1 << 31
                    && u64::from(desc.size) <= self.device.max_buffer_length();
                if desc.size == 0 || (desc.size > MAX_BUFFER_BYTES && !big) {
                    return Err(bad("buffer size"));
                }
                let size = desc.size as usize;
                let placed = match self.take_placement(id, false) {
                    Some((h, offset, reserved)) => {
                        let sa = self
                            .device
                            .heap_buffer_size_and_align(size, StorageMode::Shared);
                        let made = if sa.size as u64 > reserved {
                            Err(format!("buffer takes {} of {reserved} bytes", sa.size))
                        } else {
                            h.heap.new_buffer(&self.device, size, offset)
                        };
                        match made {
                            Ok(buffer) => Some((buffer, h)),
                            Err(e) => {
                                self.unplaced(&e);
                                None
                            }
                        }
                    }
                    None => None,
                };
                if let Some((buffer, h)) = placed {
                    // aliased memory: initial data (none from D3D12) is written over it
                    if !matches!(init, Data::None) {
                        let bytes = init.resolve(heap).ok_or_else(heap_err)?;
                        let bytes = bytes
                            .get(..size)
                            .ok_or(bad("initial data shorter than the buffer"))?;
                        buffer.write(0, bytes).map_err(metal)?;
                    }
                    let b =
                        bind::Buf::new_placed(buffer, desc.size.into(), desc.structure_stride, h);
                    b.touch();
                    self.stats.placed_resources += 1;
                    self.objects.insert(id, Object::Buffer(Arc::new(b)));
                    self.n12_buffer(id);
                } else {
                    let bytes = match init {
                        Data::None => None,
                        init => {
                            let bytes = init.resolve(heap).ok_or_else(heap_err)?;
                            Some(
                                bytes
                                    .get(..size)
                                    .ok_or(bad("initial data shorter than the buffer"))?,
                            )
                        }
                    };
                    let buffer = if size <= POOLED_CREATE_MAX {
                        // Small buffers come from the recycled pool (Destroy gives them
                        // back once the GPU is done): Wine's d2d1 makes a constant buffer
                        // per draw, and a fresh MTLBuffer is an IOKit round trip here plus
                        // a free on Metal's completion thread.
                        self.retire();
                        self.pool.collect(self.release_serial());
                        let b = self.pool.take(&self.device, size).map_err(metal)?;
                        match bytes {
                            Some(bytes) => b.write(0, bytes).map_err(metal)?,
                            // a fresh MTLBuffer reads as zeros: a recycled one too
                            None => b.zero(0, size).map_err(metal)?,
                        }
                        self.stats.pooled_creates += 1;
                        b
                    } else {
                        match bytes {
                            None if self.untracked => self.device.new_buffer_ordered(
                                size,
                                vmmate_metal::untracked::Hazards::Ordered,
                            ),
                            Some(bytes) if self.untracked => {
                                self.device.new_buffer_with_bytes_ordered(bytes)
                            }
                            None => self.device.new_buffer(size),
                            Some(bytes) => self.device.new_buffer_with_bytes(bytes),
                        }
                        .map_err(metal)?
                    };
                    let b = bind::Buf::new(buffer, desc.size.into(), desc.structure_stride);
                    self.objects.insert(id, Object::Buffer(Arc::new(b)));
                    self.n12_buffer(id);
                }
            }
            Cmd::CreateTexture2D {
                id,
                desc,
                row_pitch,
                init,
            } => {
                let (w, h) = (desc.width, desc.height);
                // D3D11_RESOURCE_MISC_TEXTURECUBE
                let cube = desc.misc_flags & 4 != 0;
                let slices = desc.array_size;
                let ty = match (cube, slices) {
                    (_, 0) | (_, 2049..) => return Err(bad("array size")),
                    (false, 1) => TextureType::D2,
                    (false, _) => TextureType::D2Array,
                    (true, 6) => TextureType::Cube,
                    (true, n) if n.is_multiple_of(6) => TextureType::CubeArray,
                    (true, _) => return Err(bad("cube array size")),
                };
                if cube && w != h {
                    return Err(bad("cube texture not square"));
                }
                if desc.sample_count == 0 || desc.sample_count > 8 {
                    return Err(bad("sample count"));
                }
                // Subresource 0 (the producer sends the others as updates).
                let init = match init {
                    Data::None => None,
                    d => Some(d.resolve(heap).ok_or_else(heap_err)?),
                };
                let t = NewTexture {
                    ty,
                    format: desc.format,
                    bind_flags: desc.bind_flags,
                    size: (w, h, 1),
                    mip_levels: desc.mip_levels,
                    slices,
                    samples: desc.sample_count,
                    cpu_written: cpu_written(desc.usage, desc.cpu_access),
                    non_default_usage: desc.usage != 0 || desc.cpu_access != 0,
                };
                self.create_texture(op, id, t, init, (row_pitch, 0))?;
            }
            Cmd::CreateView { id, kind, desc } => self.create_view(op, id, kind, &desc)?,
            Cmd::CreateShader { .. }
            | Cmd::CreateInputLayout { .. }
            | Cmd::CreateBlendState { .. }
            | Cmd::CreateRasterizerState { .. }
            | Cmd::CreateDepthStencilState { .. } => self.create_state(cmd, heap)?,
            Cmd::CreateSampler { id, desc } => {
                self.fresh(op, id)?;
                let d = formats::sampler(&desc).map_err(|e| match e {
                    formats::SamplerError::Bad(what) => bad(what),
                    formats::SamplerError::Unsupported(what) => unsupported(what),
                })?;
                let s = self.device.new_sampler(&d).map_err(metal)?;
                let twin = match a8border::twin(&d).filter(|_| self.a8_border) {
                    Some(t) => Some(Arc::new(self.device.new_sampler(&t).map_err(metal)?)),
                    None => None,
                };
                self.objects
                    .insert(id, Object::Sampler(Arc::new(s), d, twin));
            }
            Cmd::Destroy { id } => {
                // native-list entries (Reg12) resolve until the GPU passed this point; Pso12
                // and RootSig12 ids live only there
                if self.n12_destroy(id) && !self.objects.contains_key(&id) {
                    return Ok(None);
                }
                // Bindings and passes hold their own references (like a D3D11 context).
                // an upscale context (protocol 1.22) is not an object: its scalers go
                let Some(gone) = self.objects.remove(&id) else {
                    return if self.upscale.forget(id) {
                        Ok(None)
                    } else {
                        Err(ExecError::UnknownId { op, id })
                    };
                };
                // A buffer of the pool's sizes goes back to it once the commands encoded
                // so far completed and nothing binds it any more (pool::collect).
                if let Some(memory) = self.tiles.forget(id) {
                    self.release_after_gpu(memory);
                }
                self.frame_copies.forget(id);
                self.layer_zc.forget(id);
                let destroyed_parent =
                    if !self.tbdr.clear_live_is_empty() || !self.tbdr.lazy_depth.is_empty() {
                        match &gone {
                            Object::Texture(t, _) => Some(crate::tbdr::spec_id(t)),
                            Object::View(v) => Some(crate::tbdr::spec_id(&v.parent)),
                            Object::Uav(u) => match &u.target {
                                crate::compute::UavTarget::Texture(v) => {
                                    Some(crate::tbdr::spec_id(&v.parent))
                                }
                                crate::compute::UavTarget::Buffer { .. } => None,
                            },
                            _ => None,
                        }
                    } else {
                        None
                    };
                if !self.tbdr.lazy_depth.is_empty() {
                    self.tbdr.lazy_depth.detach_object(id);
                }
                match gone {
                    Object::Buffer(b) => {
                        self.forget_buffer_va(id);
                        self.pool.retire_buf(self.encoding_serial(), b)
                    }
                    // tile memory goes once the GPU is done with what mapped it
                    Object::TilePool(Some(p)) => self.release_after_gpu(Box::new(p)),
                    Object::Heap(Some(h)) => self.n12_placed_gone(h),
                    _ => {}
                }
                // an imported surface's use: given back once the GPU is done with it
                self.cpu_uploads.remove(&id);
                if let Some(u) = self.surface_uses.remove(&id) {
                    self.release_after_gpu(Box::new(u));
                }
                if !self.memory.is_empty() {
                    self.memory.retain(|_, (owner, _)| *owner != id);
                }
                if let Some(pid) = destroyed_parent {
                    self.tbdr.prune_clear_live_one(pid);
                    self.tbdr.prune_lazy_depth_live_one(pid);
                }
            }
            Cmd::UpdateSubresource {
                id,
                subresource,
                dst_box,
                row_pitch,
                depth_pitch,
                data,
            } => {
                // Copied out first (the heap is shared with the producer: no double fetch),
                // except with zero-copy uploads: every update path reads the payload once
                // and takes its sizes from the command, so bytes the producer changes later
                // change only what lands, and a blit may read the heap range in place.
                let copied;
                let (data, from_heap) = if self.zc_on() {
                    let bytes = data.resolve(heap).ok_or_else(heap_err)?;
                    let at = data.heap_ref(heap.len()).map(|h| h.start);
                    let wrap = at.and_then(|_| self.heap_buffer(heap));
                    (bytes, wrap.zip(at))
                } else if self.heap_trusted() {
                    (data.resolve(heap).ok_or_else(heap_err)?, None)
                } else {
                    copied = data.resolve(heap).ok_or_else(heap_err)?.to_vec();
                    vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, copied.len() as u64);
                    vmmate_bstats::unix::add(
                        vmmate_bstats::col::COPY_RESOLVE_BYTES,
                        copied.len() as u64,
                    );
                    (&copied[..], None)
                };
                match self.object(op, id)? {
                    Object::Buffer(b) => {
                        if subresource != 0 {
                            return Err(bad("buffer subresource"));
                        }
                        let b = b.clone();
                        let (start, end) = match dst_box {
                            Some(x) => (u64::from(x.left), u64::from(x.right)),
                            None => (0, b.len),
                        };
                        if start >= end || end > b.len {
                            return Err(bad("buffer update range"));
                        }
                        let src = data
                            .get(..(end - start) as usize)
                            .ok_or(bad("update data shorter than the range"))?;
                        self.update_buffer_from(op, id, &b, start as usize, src, from_heap)?;
                    }
                    Object::Texture(t, f) => {
                        let (t, f) = (t.clone(), *f);
                        let (level, slice) = subresource_of(op, &t, subresource)?;
                        let b = tex_box(op, &t, level, dst_box)?;
                        let row = match row_pitch {
                            0 => b.1.0 as usize * formats::d3d_bytes_per_pixel(f, t.format()),
                            p => p as usize,
                        };
                        let image = match depth_pitch {
                            0 => row * b.1.1 as usize,
                            p => p as usize,
                        };
                        let pitches = (row, image);
                        let t = if !self.tbdr.lazy_depth.is_empty()
                            && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&t))
                        {
                            // Validate box, layout, and data length before promoting (M1).
                            let fit = t.fit_box(level, b);
                            t.check_box(level, slice, fit)
                                .map_err(|_| bad("texture box outside the subresource"))?;
                            let layout = formats::DsLayout::of(f)
                                .ok_or(ExecError::UnsupportedFormat { op, format: f })?;
                            let need = image_len(layout.bytes(), fit.1, pitches.0, pitches.1)
                                .map_err(metal)?;
                            if data.len() < need {
                                return Err(bad("update data shorter than the box"));
                            }
                            self.upgrade_depth_stencil_arc(
                                op,
                                t,
                                vmmate_gpucmd::lazydepth::UpgradeReason::Upload,
                                false,
                            )?
                        } else {
                            self.cpu_hot(op, id, t, (level, slice), b)?
                        };
                        self.update_texture_from(
                            op,
                            &t,
                            f,
                            (level, slice),
                            b,
                            data,
                            pitches,
                            from_heap,
                        )?;
                    }
                    _ => {
                        return Err(ExecError::WrongKind {
                            op,
                            id,
                            expected: "buffer or texture",
                        });
                    }
                }
            }
            Cmd::BeginPass { colors, depth } => {
                // The previous pass's encoder may still be open (`passes`): continued
                // below if this pass has the same attachments and loads, else ended.
                let linger = std::mem::take(&mut self.linger) && self.encoder_open();
                // an Ext::ResolveHint names this pass (void past it)
                self.tbdr.pass_hint = self.take_resolve_hint();
                if self.tbdr.cover_on() {
                    self.tbdr.clear_pg_srvs();
                }
                let prev = self.prev_pass.take();
                self.pass = None;
                // Passes are self-contained unless Ext::PersistPass negotiated persistence
                // (protocol 1.40).
                if !self.persist_pass {
                    self.bind.reset();
                    if self.lookahead.on {
                        self.lookahead.live = Default::default();
                    }
                } else {
                    // Per-pass UAV write fence flag resets even when bindings persist.
                    self.bind.ps_wrote = false;
                    // Notify TB2 speculation of any persisted SRV/UAV bindings while the
                    // previous pass's lingering encoder may still revive its DontCare stores.
                    self.spec_read_persisted_bindings(op);
                }
                let mut pass = Pass {
                    targets: Default::default(),
                    layers: [Layers::SINGLE; COLOR_SLOTS],
                    depth_layers: Layers::SINGLE,
                    loads: [Load::DontCare; COLOR_SLOTS],
                    formats: [None; COLOR_SLOTS],
                    count: 0,
                    depth: None,
                    depth_load: Load::DontCare,
                    stencil_load: Load::DontCare,
                    width: 0,
                    samples: 1,
                    height: 0,
                    opened: false,
                    depth_unorm: 0,
                    skip_ok: false,
                    parents: Default::default(),
                    depth_parent: None,
                    failed: false,
                    orig_sig: vmmate_metal::MrtPassSig {
                        formats: [0; COLOR_SLOTS],
                        samples: 1,
                    },
                    cover_load_mask: 0,
                    cover_applied_mask: 0,
                    cover_pending: None,
                    first_draw_checked: false,
                };
                // Attachments may differ in size (D3D9 and D3D11 allow a depth buffer
                // larger than the render target): the pass covers the smallest. They
                // must share the sample count (D3D11 and Metal both require it).
                let mut size: Option<(u32, u32, u32)> = None;
                let mut same_size = |t: &Texture| match size {
                    None => {
                        size = Some((t.width(), t.height(), t.samples()));
                        Ok(())
                    }
                    Some((_, _, s)) if s != t.samples() => {
                        Err(bad("render targets of different sample counts"))
                    }
                    Some((w, h, s)) => {
                        size = Some((w.min(t.width()), h.min(t.height()), s));
                        Ok(())
                    }
                };
                // Layered views (arrays, 3D plane ranges) must all have one layer count.
                let mut count = None;
                let mut same_layers = |l: Layers| match count {
                    None => {
                        count = Some(l.count);
                        Ok(())
                    }
                    Some(n) if n == l.count => Ok(()),
                    Some(_) => Err(bad("render targets of different array sizes")),
                };
                for (i, c) in colors.iter().enumerate() {
                    if c.rtv == 0 {
                        continue;
                    }
                    let (tex, layers) = self.target(op, c.rtv, ViewKind::RenderTarget)?;
                    self.touch_view(c.rtv);
                    same_size(&tex)?;
                    same_layers(layers)?;
                    pass.layers[i] = layers;
                    pass.loads[i] = match c.load {
                        LoadAction::Load => Load::Load,
                        LoadAction::Clear => Load::Clear(c.clear.map(f64::from)),
                        LoadAction::DontCare => Load::DontCare,
                    };
                    pass.formats[i] = Some(tex.format());
                    pass.samples = pass.samples.max(tex.samples());
                    pass.targets[i] = Some(tex);
                    if let Some(Object::View(v)) = self.objects.get(&c.rtv) {
                        pass.parents[i] = Some(v.parent.clone());
                    }
                    pass.count = i + 1;
                }
                if let Some(p) = self.fg_depth.as_mut() {
                    p.bind(0, (0, 0));
                }
                if depth.dsv != 0 {
                    let (tex, layers) = self.target(op, depth.dsv, ViewKind::DepthStencil)?;
                    self.touch_view(depth.dsv);
                    same_size(&tex)?;
                    same_layers(layers)?;
                    pass.depth_layers = layers;
                    if depth.clear_depth.is_nan() {
                        return Err(bad("depth clear value"));
                    }
                    // LoadAction values: Load 0, Clear 1, DontCare 2.
                    let load = |v: u32| match v {
                        0 => Ok(Load::Load),
                        1 => Ok(Load::Clear(())),
                        2 => Ok(Load::DontCare),
                        _ => Err(bad("depth/stencil load action")),
                    };
                    let clear_d = f64::from(depth.clear_depth.clamp(0.0, 1.0));
                    let clear_s = u32::from(depth.clear_stencil);
                    pass.depth_load = match load(depth.depth_load)? {
                        Load::Clear(()) => Load::Clear(clear_d),
                        Load::Load => Load::Load,
                        Load::DontCare => Load::DontCare,
                    };
                    pass.stencil_load = match load(depth.stencil_load)? {
                        Load::Clear(()) => Load::Clear(clear_s),
                        Load::Load => Load::Load,
                        Load::DontCare => Load::DontCare,
                    };
                    pass.samples = pass.samples.max(tex.samples());
                    if let Some(p) = self.fg_depth.as_mut() {
                        let size = (tex.width(), tex.height());
                        p.bind(depth.dsv, size);
                        if depth.depth_load == 1 {
                            p.clear(depth.dsv, size, clear_d as f32);
                        }
                    }
                    pass.depth = Some(tex);
                    (pass.depth_unorm, pass.depth_parent) = match self.objects.get(&depth.dsv) {
                        Some(Object::View(v)) => (v.depth_unorm, Some(v.parent.clone())),
                        _ => (0, None),
                    };
                    if !self.tbdr.lazy_depth.is_empty()
                        && let Load::Clear(s) = pass.stencil_load
                        && let Some(Object::View(v)) = self.objects.get(&depth.dsv)
                    {
                        let pid = crate::tbdr::spec_id(&v.parent);
                        if self.tbdr.lazy_depth.is_lazy(pid) {
                            let range = Self::view_subresource_range(v);
                            let whole_pass = size.is_none_or(|(w, h, _)| {
                                pass.depth
                                    .as_ref()
                                    .is_some_and(|t| (t.width(), t.height()) == (w, h))
                            });
                            let same_stencil = self.tbdr.lazy_depth.range_uniform_eq(
                                pid,
                                range.mip_start,
                                range.mip_count,
                                range.slice_start,
                                range.slice_count,
                                s as u8,
                            );
                            if whole_pass || same_stencil {
                                self.tbdr.lazy_depth.note_stencil_clear(
                                    pid,
                                    range.mip_start,
                                    range.mip_count,
                                    range.slice_start,
                                    range.slice_count,
                                    s as u8,
                                );
                                // `Depth32Float` has no stencil attachment; dropping the recorded
                                // stencil clear keeps stencil-only `LC` passes mergeable.
                                pass.stencil_load = Load::DontCare;
                            } else {
                                // Partial-area stencil clear (depth larger than colour RT) with a
                                // different stencil value: outer pixels must keep their old
                                // stencil, so promote now and let Metal clear only the pass area.
                                let parent = v.parent.clone();
                                self.upgrade_depth_stencil_arc(
                                    op,
                                    parent,
                                    vmmate_gpucmd::lazydepth::UpgradeReason::StencilDraw,
                                    false,
                                )?;
                                if let Some(Object::View(v)) = self.objects.get(&depth.dsv) {
                                    pass.depth = Some(v.texture.clone());
                                    pass.depth_parent = Some(v.parent.clone());
                                }
                            }
                        }
                    }
                }
                // No attachment at all (UAV-only rendering): the viewport bounds the
                // raster; the pass is as large as Metal allows.
                let (w, h, _) = size.unwrap_or((MAX_TEXTURE_DIM, MAX_TEXTURE_DIM, 1));
                (pass.width, pass.height) = (w, h);
                pass.orig_sig =
                    vmmate_metal::MrtPassSig::of(&pass.formats[..pass.count], pass.samples);
                self.stats.passes += 1;
                self.tbdr.note_pass();
                self.bind.pipe_dirty = true;
                // Held clears of this pass's attachments become its load actions.
                if !self.held_clears.is_empty() {
                    self.fold_clears(&mut pass);
                }
                // Held discards: attachments still loading what was discarded load
                // nothing (`tbdr`).
                if !self.tbdr.held_discards.is_empty() {
                    self.discard_loads(&mut pass);
                }
                // `VMMATE_GPU_MRT_DEGRADE=1` (default off): apply learned trailing-MRT trim
                // ONLY for pass signatures that previously failed in Metal (`learned_trim` is
                // unconditionally `None` when the switch is off or before any real failure).
                // Applied before `blind_pass`, `lookahead.live.pass`, and `kill_by_pass` so
                // dropped slots never hash into BLIND/lookahead or kill lingering stores.
                let mut dropped_clears: Vec<HeldClear> = Vec::new();
                if let Some(keep_len) = self.mrt_degrade.learned_trim(pass.orig_sig)
                    && keep_len < pass.count
                {
                    let old_count = pass.count;
                    for i in keep_len..old_count {
                        if let (Load::Clear(rgba), Some(view), Some(parent)) =
                            (pass.loads[i], &pass.targets[i], &pass.parents[i])
                        {
                            dropped_clears.push(HeldClear {
                                view: view.clone(),
                                parent: parent.clone(),
                                layers: pass.layers[i],
                                what: ClearValue::Color(rgba),
                                elide: None,
                            });
                        }
                        pass.targets[i] = None;
                        pass.formats[i] = None;
                        pass.parents[i] = None;
                        pass.loads[i] = Load::DontCare;
                    }
                    pass.count = keep_len;
                    self.tbdr.note_tile_degraded();
                }
                // BLIND: the aspects this pass may open blind (`tbdr`)
                self.tbdr.blind_pass = match pass.depth_parent.as_ref() {
                    Some(p) if self.tbdr.blind.mode != vmmate_gpucmd::dsblind::Mode::Off => {
                        let id = self.tbdr.spec_track(p);
                        let sig = crate::tbdr::pass_sig(
                            pass.parents[..pass.count].iter().map(Option::as_ref),
                            Some(p),
                        );
                        self.tbdr.blind.begin_pass(sig, id)
                    }
                    _ => {
                        self.tbdr.blind.end_pass();
                        0
                    }
                };
                // (the pass exists from here: the ids a lookahead scan starts from)
                if self.lookahead.on {
                    let mut rtv = [0u32; COLOR_SLOTS];
                    for (id, c) in rtv[..pass.count].iter_mut().zip(colors.iter()) {
                        *id = c.rtv;
                    }
                    self.lookahead.live.pass = Some((rtv, depth.dsv));
                }
                // The lingering encoder's attachments this pass clears or does not load
                // need no store (undone below if the pass continues that encoder). Never
                // altered on the default path when Metal succeeds; skipped only when
                // `VMMATE_GPU_MRT_DEGRADE=1` on an over-budget pass or after this signature
                // has already failed once in Metal so a failing pass cannot wipe Pass 1.
                // Note (880 row 904 N1): on the very FIRST failure of a signature with
                // `VMMATE_GPU_MRT_DEGRADE` unset, `kill_by_pass` still drops the lingering
                // encoder's stores of attachments this pass would not load (accepted: once
                // per signature, and the failing pass's output is already wrong; subsequent
                // opens of that signature see `has_failed == true` and preserve Pass 1).
                let skip_kill = (self.mrt_degrade.degrade_enabled()
                    && self
                        .tile_limits
                        .exceeds_conservative(&pass.formats[..pass.count], pass.samples))
                    || self.mrt_degrade.has_failed(pass.orig_sig);
                if linger && !skip_kill {
                    self.kill_by_pass(&pass);
                }
                // The other held clears go first (they came first), ending any open
                // encoder.
                if !self.held_clears.is_empty() {
                    self.flush_clears_for(&pass);
                }
                if !dropped_clears.is_empty() {
                    // Flush any earlier unfolded held clears targeting dropped slots' parents
                    // before encoding the later BeginPass clears so D3D command order holds.
                    if !self.held_clears.is_empty() {
                        let (now, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held_clears)
                            .into_iter()
                            .partition(|c| {
                                dropped_clears
                                    .iter()
                                    .any(|d| Arc::ptr_eq(&d.parent, &c.parent))
                            });
                        if !now.is_empty() {
                            self.held_clears = now;
                            self.flush_clears_with(crate::tbdr::FlushClass::Pass);
                        }
                        self.held_clears = keep;
                    }
                    for hc in &dropped_clears {
                        self.encode_clear(hc);
                    }
                }
                // Invalidate all attached parents AFTER `flush_clears_for` (a merged pass
                // skips `open_pass`, and any clear flushed for an attachment is about to be
                // rendered into or may store DontCare).
                self.clearelide_invalidate_pass(&pass);
                // skip-draw: may this pass's draws be skipped for a frame (every attachment
                // redrawn each frame: a back buffer, or cleared/discarded at pass starts)?
                if self.skip.on {
                    let mut ok = true;
                    for i in 0..pass.count {
                        if let Some(t) = pass.parents[i].as_ref().or(pass.targets[i].as_ref()) {
                            let cleared = !matches!(pass.loads[i], Load::Load);
                            ok &= self.skip.pass_attachment(&**t, cleared);
                        }
                    }
                    if let Some(t) = pass.depth_parent.as_ref().or(pass.depth.as_ref()) {
                        let cleared = !matches!(pass.depth_load, Load::Load)
                            && !matches!(pass.stencil_load, Load::Load);
                        ok &= self.skip.pass_attachment(&**t, cleared);
                    }
                    pass.skip_ok = ok;
                }
                let same = prev.as_ref().is_some_and(|p| p.same_attachments(&pass));
                self.stats.same_target_passes += u64::from(same);
                // ER1 (`resume`): the same textures through other views continue it too
                let lingering = linger && self.encoder_open();
                let (by_parent, _) = self.er1_begin_pass(prev.as_ref(), &pass, same, lingering);
                // tessellation pre-pass hoisting (design 12.26): a merged pass never hoists
                // (its batch holds the previous pass); others below
                let tess_predicted = self.tess_hoist.begin(crate::tess::pass_key(&pass));
                if linger && (same || by_parent) && self.encoder_open() && pass.loads_only() {
                    // Same attachments, nothing to clear: keep drawing into the open
                    // encoder (its tile contents are what Load would bring back).
                    pass.opened = true;
                    // `loads_only()` admits `Load::DontCare`, and any later mid-pass encoder end
                    // (drain-end commit, fence, copy, UAV split, upgrade) reopens with the pass
                    // loads, which would discard this pass's own earlier draws (matching
                    // `open_pass`, `lib.rs:4138-4140`).
                    pass.loads = [Load::Load; COLOR_SLOTS];
                    pass.depth_load = Load::Load;
                    pass.stencil_load = Load::Load;
                    pass.first_draw_checked = true;
                    // an attachment-less pass keeps the encoder's (viewport-sized) area
                    if pass.attachment_less()
                        && let Some(p) = prev.as_ref()
                    {
                        (pass.width, pass.height) = (p.width, p.height);
                    }
                    // A new encoder's default viewport (the producer sends its own when
                    // the app set one); under PersistPass the encoder keeps the persisted
                    // viewport unless it was cleared (viewport is None).
                    if !self.persist_pass || self.bind.viewport.is_none() {
                        let full = [0.0, 0.0, pass.width as f32, pass.height as f32, 0.0, 1.0];
                        if let Some(e) = self.cb.as_mut().and_then(|cb| cb.render_encoder()) {
                            Enc::set_viewport(e, full);
                        }
                    }
                    self.pass = Some(pass);
                    self.stats.merged_passes += 1;
                    self.tbdr.note_merged();
                    let enc = self.cb.as_mut().and_then(|cb| cb.render_encoder());
                    let revived = self.tbdr.revive(enc);
                    self.stats.store_skips = self.stats.store_skips.saturating_sub(revived);
                } else {
                    self.note_break(if (same || by_parent) && !pass.loads_only() {
                        crate::tbdr::BreakCause::ClearLoad
                    } else if same || by_parent {
                        crate::tbdr::BreakCause::Other
                    } else {
                        crate::tbdr::BreakCause::Targets
                    });
                    self.end_encoder();
                    self.tbdr.note_pass_boundary();
                    self.tess_pass_begins(tess_predicted);
                    // An attachment-less pass opens at its first draw, sized to that
                    // draw's viewport (`open_pass`): here, right after `bind.reset`, no
                    // viewport is known and the encoder would cover 16384x16384, every
                    // tile of which the GPU walks (Godot Forward+'s light-cluster raster:
                    // 3 such passes, 2.8 GPU ms a frame; d3d12-perf). Nothing is loaded or
                    // stored, so a pass without draws needs no encoder at all.
                    if self.tbdr.cover_observing() && !self.dumping() {
                        pass.cover_load_mask = pass.compute_cover_load_mask();
                    }
                    let lazy = pass.attachment_less() || self.cover_lazy(&pass);
                    self.pass = Some(pass);
                    self.er2_pass_opened();
                    if !lazy {
                        self.open_pass();
                    }
                }
            }
            Cmd::EndPass => {
                // Realize any deferred `Load::Clear` on an unopened G-COVER pass that had
                // zero draws before tearing down the pass (RP2 M4).
                if self.has_deferred_pass_clears() {
                    self.open_pass();
                }
                if self.tbdr.cover_on() {
                    self.tbdr.pass_hint = None;
                    self.tbdr.clear_pg_srvs();
                }
                self.tbdr.blind.end_pass();
                self.tbdr.note_pass_boundary();
                if self.lookahead.on {
                    self.lookahead.live.pass = None;
                }
                let pass = self.pass.take().ok_or(ExecError::NoPass { op })?;
                // Keep the encoder for the next pass to continue (`passes`), unless pixel
                // shader UAV writes must be ordered before what follows (ER1, `resume`: its
                // draws are checked against them instead), or a dump needs the attachments
                // stored now.
                let mut uav_end = false;
                if self.passopt.merge && !self.dumping() && self.encoder_open() {
                    if !self.bind.ps_wrote || self.er1_linger_after_uav() {
                        self.prev_pass = Some(pass);
                        self.linger = true;
                        return Ok(None);
                    }
                    uav_end = true;
                }
                if self.tbdr.report_on() {
                    self.note_break(if uav_end {
                        crate::tbdr::BreakCause::UavSplit
                    } else {
                        crate::tbdr::BreakCause::Other
                    });
                }
                self.end_encoder();
                if self.dumping() {
                    self.command_buffer();
                    if let (Some(cb), Some(d)) = (self.cb.as_mut(), self.dump.as_mut()) {
                        let out = crate::dump::PassOut {
                            targets: &pass.targets[..pass.count],
                            depth: pass.depth.as_ref(),
                            width: pass.width,
                            height: pass.height,
                        };
                        d.end_pass(&self.device, cb, out);
                    }
                }
                self.prev_pass = Some(pass);
            }
            Cmd::SetState { state } => match self.resolve_state(op, &state) {
                Ok(s) => {
                    self.bind.set_state(Some(s));
                    if self.lookahead.on {
                        self.lookahead.live.state = Some(state);
                    }
                }
                Err(e) => {
                    // Never draw with stale state after a bad SetState.
                    self.bind.set_state(None);
                    if self.lookahead.on {
                        self.lookahead.live.state = None;
                    }
                    return Err(e);
                }
            },
            Cmd::SetDynamic { state } => {
                if state.blend_factor.iter().any(|v| v.is_nan()) {
                    return Err(bad("blend factor"));
                }
                // D3D uses the low 8 bits of StencilRef.
                self.bind
                    .set_dynamic(state.blend_factor, state.stencil_ref & 0xff);
            }
            Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            } => {
                for (i, vb) in buffers.iter().enumerate() {
                    let slot = start_slot as usize + i; // < 16, checked by the decoder
                    let binding = match vb.buffer {
                        0 => None,
                        id => {
                            let buffer = self.buffer(op, id)?;
                            // restrided on the CPU at draws: never updated by a blit
                            if bind::needs_restride(vb.stride) {
                                buffer.mark_cpu_read();
                            }
                            Some(bind::VertexBinding {
                                buffer,
                                stride: vb.stride,
                                offset: vb.offset,
                                size: u32::MAX,
                            })
                        }
                    };
                    self.bind.set_vb(slot, binding);
                }
            }
            Cmd::SetIndexBuffer {
                buffer,
                format,
                offset,
            } => {
                self.bind.ib = match buffer {
                    0 => None,
                    id => {
                        let (ty, size) = formats::index_type(format).ok_or(bad("index format"))?;
                        let buffer = self.buffer(op, id)?;
                        // range-checked on the CPU at indexed draws: never updated by a blit
                        buffer.mark_cpu_read();
                        Some(bind::IndexBinding {
                            buffer,
                            ty,
                            size,
                            offset,
                            shifted: None,
                        })
                    }
                };
            }
            Cmd::SetConstantBuffer {
                stage,
                slot,
                buffer,
                offset,
                size,
            } => {
                let st = binding_stage(op, stage)?;
                let cb = match buffer {
                    0 => Cb::None,
                    id => {
                        let b = self.buffer(op, id)?;
                        if u64::from(offset) >= b.len {
                            return Err(bad("constant buffer offset"));
                        }
                        Cb::Buffer(b, offset, size)
                    }
                };
                match st {
                    Some(st) => self.bind.set_cb(st, slot as usize, cb),
                    None => self.cs_set_cb(slot as usize, cb),
                }
            }
            Cmd::SetConstantBytes { stage, slot, bytes } => match binding_stage(op, stage)? {
                Some(st) => self.bind.set_cb_bytes(st, slot as usize, bytes),
                None => self.cs_set_cb_bytes(slot as usize, bytes),
            },
            Cmd::SetShaderResources {
                stage,
                start_slot,
                views,
            } => {
                let st = binding_stage(op, stage)?;
                if let Some(s) = st
                    && self.tbdr.pg_on()
                {
                    let v: Vec<u32> = views.iter().collect();
                    if self.tbdr.cover_on() && self.pass.as_ref().is_some_and(|p| !p.opened) {
                        for (i, &id) in v.iter().enumerate() {
                            let p = if id == 0 {
                                None
                            } else {
                                self.parent_of(id).map(crate::tbdr::spec_id)
                            };
                            if let Some(slot) = u32::try_from(i)
                                .ok()
                                .and_then(|i| start_slot.checked_add(i))
                            {
                                self.tbdr.queue_pg_srv(s as u8, slot, p);
                            }
                        }
                    } else {
                        self.pg_srvs(s, start_slot, &v);
                    }
                }
                for (i, id) in views.iter().enumerate() {
                    let (t, parent) = match id {
                        0 => (None, None),
                        id => {
                            let (t, p) = self.view_with_parent(op, id, ViewKind::ShaderResource)?;
                            (Some(t), Some(p))
                        }
                    };
                    if st.is_some() {
                        self.touch_view(id);
                        if id != 0 {
                            self.note_srv_bound(id);
                        }
                    }
                    let slot = start_slot as usize + i;
                    match st {
                        Some(st) => self.bind.set_srv(st, slot, t, parent),
                        None => self.cs_set_srv(slot, t),
                    }
                }
            }
            Cmd::SetSamplers {
                stage,
                start_slot,
                samplers,
            } => {
                let st = binding_stage(op, stage)?;
                for (i, id) in samplers.iter().enumerate() {
                    let (s, twin) = match id {
                        0 => (None, None),
                        id => match self.object(op, id)? {
                            Object::Sampler(s, _, twin) => (Some(s.clone()), twin.clone()),
                            _ => {
                                return Err(ExecError::WrongKind {
                                    op,
                                    id,
                                    expected: "sampler",
                                });
                            }
                        },
                    };
                    // start_slot + count <= 16, checked by the decoder
                    let slot = start_slot as usize + i;
                    match st {
                        Some(st) => self.bind.set_sampler(st, slot, s, twin),
                        None => self.cs_set_sampler(slot, s),
                    }
                }
            }
            Cmd::SetViewports { viewports } => {
                let n = if self.bind.view_arrays { 16 } else { 1 };
                for v in viewports.iter().take(n) {
                    let f = [v.x, v.y, v.width, v.height, v.min_depth, v.max_depth];
                    if f.iter().any(|x| !x.is_finite()) || v.width < 0.0 || v.height < 0.0 {
                        return Err(bad("viewport"));
                    }
                }
                self.bind.set_viewports(viewports.iter());
            }
            Cmd::SetScissors { rects } => {
                self.bind.set_scissors(rects.iter());
            }
            Cmd::ClearRenderTargetView { rtv, color } => {
                let what = ClearValue::Color(color.map(f64::from));
                self.clear_view(
                    op,
                    rtv,
                    ViewKind::RenderTarget,
                    what,
                    RawClear::Color(color),
                )?;
            }
            Cmd::ClearDepthStencilView {
                dsv,
                flags,
                depth,
                stencil,
            } => {
                if depth.is_nan() || flags & !3 != 0 {
                    return Err(bad("depth stencil clear"));
                }
                // D3D11_CLEAR_DEPTH = 1, D3D11_CLEAR_STENCIL = 2.
                let what = ClearValue::DepthStencil(
                    (flags & 1 != 0).then(|| f64::from(depth.clamp(0.0, 1.0))),
                    (flags & 2 != 0).then_some(u32::from(stencil)),
                );
                let raw = RawClear::DepthStencil(
                    (flags & 1 != 0).then_some(depth),
                    (flags & 2 != 0).then_some(stencil),
                );
                self.clear_view(op, dsv, ViewKind::DepthStencil, what, raw)?;
                if flags & 1 != 0
                    && self.fg_depth.is_some()
                    && let Ok((t, _)) = self.target(op, dsv, ViewKind::DepthStencil)
                    && let Some(p) = self.fg_depth.as_mut()
                {
                    p.clear(dsv, (t.width(), t.height()), depth.clamp(0.0, 1.0));
                }
            }
            Cmd::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                start_instance,
            } => {
                let range = bind::Range::Vertices {
                    start: start_vertex,
                    count: vertex_count,
                };
                self.draw(op, range, (start_instance, instance_count), 0)?;
                self.fg_count_draw();
            }
            Cmd::DrawIndexed {
                index_count,
                instance_count,
                start_index,
                base_vertex,
                start_instance,
            } => {
                let range = bind::Range::Indexed {
                    start: start_index,
                    count: index_count,
                    base_vertex,
                };
                self.draw(op, range, (start_instance, instance_count), base_vertex)?;
                self.fg_count_draw();
            }
            Cmd::Present {
                texture,
                hwnd,
                sync_interval,
                flags,
            } => {
                self.startup_present();
                self.lookahead_present();
                if self
                    .dump
                    .as_ref()
                    .is_some_and(|d| d.presenting_dumped_frame())
                {
                    // the presented image, whatever the windows (the diff's final image)
                    let shown = match self.object(op, texture) {
                        Ok(Object::Texture(t, _)) => Some(t.clone()),
                        Ok(Object::View(v)) => Some(v.texture.clone()),
                        _ => None,
                    };
                    if let Some(t) = shown {
                        self.note_break(crate::tbdr::BreakCause::Present);
                        self.end_encoder();
                        self.command_buffer();
                        if let (Some(cb), Some(d)) = (self.cb.as_mut(), self.dump.as_mut()) {
                            d.present_texture(&self.device, cb, &t);
                        }
                    }
                    if let Err(e) = self.sync(op, crate::SyncCause::Other) {
                        // never left tracing past its frame (its rows would grow every frame)
                        eprintln!(
                            "winemagic gpu: frame dump dropped: the GPU wait before writing failed"
                        );
                        self.dump = None;
                        return Err(e);
                    }
                }
                // (written and dropped after its frame: merging and deferred stores resume)
                if self.dump.as_mut().is_some_and(|d| d.present()) {
                    self.dump = None;
                }
                self.tbdr.frame();
                self.spec_frame();
                let (tex, parent) = match self.object(op, texture)? {
                    Object::Texture(t, _) => (t.clone(), None),
                    Object::View(v) => (v.texture.clone(), Some(v.parent.clone())),
                    _ => {
                        return Err(ExecError::WrongKind {
                            op,
                            id: texture,
                            expected: "texture or view",
                        });
                    }
                };
                // a new frame for skip-draw's budget, and a back buffer it may skip draws into
                self.skip.presented(&*tex, parent.as_deref());
                // HDR1: the window's output colour state (SDR unless its swap chain set one)
                let hdr = self
                    .hdr
                    .iter()
                    .find(|(h, _)| *h == hwnd)
                    .map(|(_, o)| *o)
                    .unwrap_or_default();
                let plain = tex.samples() == 1 && tex.texture_type() == TextureType::D2;
                // a newer image of the window replaces one deferred
                self.deferred.retain(|d| d.info.hwnd != hwnd);
                // A window with a gamma ramp (GR1): drawn through it into an 8-bit BGRA image
                // (not in HDR: Windows ignores ramps there)
                let ramp = if plain && hdr.is_sdr() {
                    self.gamma
                        .iter()
                        .find(|(h, _)| *h == hwnd)
                        .map(|(_, r)| **r)
                } else {
                    None
                };
                // (convert, swap): drawn into an 8-bit BGRA copy first (once the sink chose a
                // target: a skipped Present encodes nothing), or shown as stored (RGBA with red
                // and blue swapped on the way)
                let readable =
                    |f: PixelFormat| !f.is_integer() && !f.is_depth() && !f.is_compressed();
                let (convert, swap) = match tex.format() {
                    f if ramp.is_some() && readable(f) => (true, false),
                    PixelFormat::Bgra8Unorm | PixelFormat::Bgra8UnormSrgb => (false, false),
                    PixelFormat::Rgba8Unorm | PixelFormat::Rgba8UnormSrgb => (false, true),
                    // 10-bit and float swap chains (Wicked Engine's R10G10B10A2): an 8-bit
                    // copy is presented
                    f if readable(f) => (true, false),
                    _ => return Err(unsupported("presenting a non-8-bit texture")),
                };
                let (w, h) = (tex.width(), tex.height());
                {
                    use vmmate_bstats::{col, unix};
                    unix::add(col::PRESENT, 1);
                    unix::add(col::PRESENT_BYTES, u64::from(w) * u64::from(h) * 4);
                }
                // The hint is for this Present only; clipped to the texture (a region
                // entirely outside it says nothing usable: present everything).
                let dirty = self.present_region.take().and_then(|[l, t, r, b]| {
                    let (r, b) = (r.min(w), b.min(h));
                    if l < r && t < b {
                        Some((l, t, r - l, b - t))
                    } else {
                        None
                    }
                });
                let info = crate::PresentInfo {
                    hwnd,
                    width: w,
                    height: h,
                    sync_interval,
                    // The GPU copies the stored bytes (sRGB or not: they are what is
                    // shown) into a BGRX frame; RGBA gets its channels swapped there.
                    zero_copy: tex.samples() == 1,
                    dirty,
                    compile_waits: self.pipelines.compile_waits,
                    skipped_draws: self.stats.skipped_draws,
                    scaling: vmmate_gpucmd::cmd::present_flags::scaling(flags),
                    deferred: false,
                    shared: crate::shared::SHARED.holds(&tex)
                        || parent
                            .as_ref()
                            .is_some_and(|p| crate::shared::SHARED.holds(p)),
                };
                let fmt = crate::present::Shown {
                    ramp,
                    convert,
                    swap,
                    hdr,
                    plain,
                };
                let target = sink.target(&info);
                // the frame's depth target goes with a feed's copy; every Present
                // ends the frame's tracking
                let depth = self.fg_depth.as_mut().and_then(|p| p.take((w, h)));
                if let crate::Target::Defer(due) = target {
                    // VMMATE_HEADLESS_FRAME_CAP: no copy now; the texture is shown once `due`
                    // passed unless a newer Present of the window comes first
                    self.stats.presents += 1;
                    self.deferred.push(crate::present::Deferred {
                        due,
                        writes: self.writes,
                        op,
                        texture,
                        tex,
                        fmt,
                        info: crate::PresentInfo {
                            deferred: true,
                            dirty: None,
                            ..info
                        },
                    });
                    return Ok(None);
                }
                self.layer_zc.flip = vmmate_gpucmd::cmd::present_flags::flip(flags);
                self.present_out(op, texture, tex, fmt, &info, target, sink, depth)?;
                self.stats.presents += 1;
            }
            Cmd::Fence { value } => {
                self.stats.fences += 1;
                // Asynchronous: signalled now if the GPU is idle, else when it gets
                // there (a failed command buffer still signals: the producer must not
                // hang).
                return Ok(self.fence(value));
            }
        }
        Ok(None)
    }
}

/// What the pipeline key of a draw with state `st` into `pass` is made of
/// (`pipeline::draw_key`). Vertex draws through a geometry shader or stream output take no depth
/// bias (`z_bias`): the key's variant follows from the geometry stage.
fn key_parts<'a>(st: &'a bind::State, pass: &Pass, b: &bind::Bindings) -> pipeline::KeyParts<'a> {
    pipeline::KeyParts {
        vs: st.vs.index,
        writes_layer: st.vs.writes_layer,
        ps: st.ps.as_ref().map_or(u32::MAX, |p| p.index),
        layout: st.layout.as_deref(),
        strides: pipeline::bound_strides(b.dynamic_strides, st.layout.is_some(), |s| {
            b.vbs[s].as_ref().map_or(0, |v| v.stride)
        }),
        colors: pass.formats,
        depth: pass.depth_format(),
        depth_unorm: pass.depth_unorm,
        samples: pass.samples,
        blend: st.blend,
        primitive: st.primitive,
        topology: st.topology,
        sample_mask: st.sample_mask,
        bias: st.raster.bias[0],
        gs: pipeline::geometry_stage(
            b.so.as_ref().map(|so| (so.index, so.index12)),
            b.so12.is_some(),
            b.gs.as_ref().map(|g| g.index),
        ),
        tess: b
            .tess
            .as_ref()
            .map_or((u32::MAX, u32::MAX), |(h, d)| (h.index, d.index)),
    }
}

/// The NDC depth offset of D3D's constant depth bias, for draws into a UNORM depth
/// attachment: D24 is stored as float, where Metal scales the bias by each primitive's
/// exponent, and Metal's D16 bias is off by a few units: `DepthBias / (2^n - 1)` clamped
/// by DepthBiasClamp, over the viewport's depth range. None for other draws, and for vertex
/// draws through a geometry shader or stream output (mesh functions that take no bias).
fn z_bias(pass: &Pass, st: &bind::State, b: &bind::Bindings) -> Option<f32> {
    if b.gs.is_some() || b.so.is_some() {
        return None;
    }
    depth_bias(pass, st, b.viewport.as_ref())
}

/// [`z_bias`] of any draw: a D3D12 mesh draw (`mesh12`) takes it whatever the geometry
/// stage holds (its amplification shader is not `Bindings::gs`), at `MESH_ZBIAS_SLOT`.
pub(crate) fn depth_bias(
    pass: &Pass,
    st: &bind::State,
    viewport: Option<&vmmate_gpucmd::cmd::Viewport>,
) -> Option<f32> {
    let [bias, _, clamp] = st.raster.bias;
    if pass.depth_unorm == 0 || bias == 0.0 {
        return None;
    }
    let mut d = bias / pass.depth_unorm as f32;
    if clamp > 0.0 {
        d = d.min(clamp);
    } else if clamp < 0.0 {
        d = d.max(clamp);
    }
    let range = viewport.map_or(1.0, |v| v.max_depth - v.min_depth);
    Some(if range.abs() > f32::EPSILON {
        d / range
    } else {
        d
    })
}
