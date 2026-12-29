//! CreateView, and the lazy pixel-format-view upgrade of textures.
//!
//! Textures are created without `MTLTextureUsagePixelFormatView`: on Apple GPUs that
//! usage disables lossless compression, which made every Present of a 1280x720 BGRA8
//! swap chain ~8% slower (0.84 -> 0.91 ms, M2, interleaved release runs). Swizzled views
//! (X8 SRVs, app component mappings) and views in the sRGB twin of the texture's format
//! (the sRGB RTVs DXGI allows on swap chain buffers) need no usage
//! ([`PixelFormat::needs_format_view`]; vmmate-metal tests/format_views.rs). The first view
//! that needs another layout (typeless families) recreates the texture with the usage
//! ([`Executor::upgrade_texture`]): its contents are copied by a blit ordered with the
//! surrounding work, and every object and binding that referred to the old texture (the
//! texture itself and its views) is pointed at the new one. That happens once per
//! texture, usually right after creation (OBS creates its views before drawing).

use crate::formats::{self, dxgi, pixel_format};
use crate::{BufAddr, ExecError, Executor, Object, View, ViewSpec};
use std::sync::{Arc, OnceLock};
use vmmate_gpucmd::cmd::{ViewDesc, ViewKind};
use vmmate_metal::{
    Layers, NO_SWIZZLE, PixelFormat, StorageMode, Swizzle, Texture, TextureType, TextureUsage,
};

/// `VMMATE_GPU_LEAN_VIEWS` (default on, `0` off): swizzled and sRGB-twin views
/// are made without pixel-format-view usage, and D3D12 placed X8 textures and aliased render
/// targets and UAVs are made without it. `0` restores the earlier rules: any reinterpretation or
/// swizzle upgrades the texture, and placed X8 and aliased textures take the usage up front.
pub(crate) fn lean_views() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_GPU_LEAN_VIEWS").ok().as_deref())
    })
}

impl Executor {
    pub(crate) fn create_view(
        &mut self,
        op: u16,
        id: u32,
        kind: ViewKind,
        desc: &ViewDesc,
    ) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        let unsupported = |what| ExecError::Unsupported { op, what };
        // (taken by this view only when it names this id: a stale one goes)
        let app_swizzle = self
            .view_swizzle
            .take()
            .filter(|&(v, _)| v == id && kind == ViewKind::ShaderResource)
            .map(|(_, s)| s);
        self.fresh(op, id)?;
        let (mut texture, tex_format) = match self.object(op, desc.resource)? {
            Object::Texture(t, f) => (t.clone(), *f),
            // FirstElement/NumElements arrive in mip/mip_levels (recorder contract).
            Object::Buffer(b) if kind == ViewKind::ShaderResource => {
                if !matches!(
                    desc.dimension,
                    crate::compute::DIM_BUFFER | crate::compute::DIM_BUFFEREX
                ) {
                    return Err(bad("view dimension of a buffer"));
                }
                let b = b.clone();
                let (t, addr_fmt) =
                    self.buffer_srv(op, &b, desc.format, desc.mip, desc.mip_levels)?;
                // the address path's range (heap records read the texels there)
                let addr = (addr_fmt != 0).then(|| {
                    let bpp = if (6..=8).contains(&desc.format) {
                        12
                    } else {
                        pixel_format(desc.format).map_or(0, |p| p.bytes_per_pixel() as u64)
                    };
                    let off = u64::from(desc.mip) * bpp;
                    let len = (u64::from(desc.mip_levels) * bpp).min(b.len.saturating_sub(off));
                    BufAddr {
                        buf: b.clone(),
                        offset: off,
                        len,
                        format: addr_fmt,
                    }
                });
                self.objects.insert(
                    id,
                    Object::View(View {
                        kind,
                        resource: desc.resource,
                        texture: t.clone(),
                        parent: t,
                        spec: None,
                        layers: Layers::SINGLE,
                        depth_unorm: 0,
                        addr,
                    }),
                );
                return Ok(());
            }
            _ => {
                return Err(ExecError::WrongKind {
                    op,
                    id: desc.resource,
                    expected: "texture",
                });
            }
        };
        match (kind, texture.format().is_depth()) {
            (ViewKind::DepthStencil, false) => {
                return Err(bad("depth stencil view of a color texture"));
            }
            (ViewKind::RenderTarget, true) => {
                return Err(bad("render target view of a depth texture"));
            }
            _ => {}
        }
        // Depth is never reinterpreted: depth SRV/DSV formats view it as is. The stencil SRV
        // formats view the stencil aspect (Metal's X32_Stencil8 view of Depth32Float_Stencil8;
        // D24S8 is stored as D32FS8). Under `VMMATE_GPU_LAZY_DEPTH=1`, a lazy `Depth32Float`
        // texture validates stencil-SRV rules here and promotes only after all dimension/range
        // checks pass (below, alongside `upgrade_texture`).
        let lazy_ds = !self.tbdr.lazy_depth.is_empty()
            && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&texture));
        let stencil = (texture.format().has_stencil() || lazy_ds)
            && formats::is_stencil_view_format(desc.format);
        let format = if stencil {
            if kind != ViewKind::ShaderResource {
                return Err(bad("stencil format of a depth stencil view"));
            }
            // (a texture2d_ms<uint> stencil read: not translated or tested yet)
            if texture.texture_type() == TextureType::D2Multisample {
                return Err(unsupported("stencil views of multisampled textures"));
            }
            PixelFormat::X32Stencil8
        } else if texture.format().is_depth() {
            if !formats::is_depth_view_format(desc.format) {
                return Err(unsupported("stencil views of depth textures"));
            }
            texture.format()
        } else if desc.format == dxgi::UNKNOWN {
            texture.format()
        } else if texture.texture_type() == TextureType::D2Multisample {
            // Multisampled textures are never reinterpreted (no format views).
            match pixel_format(desc.format) {
                Some(f) if f == texture.format() => f,
                _ => return Err(unsupported("format views of multisampled textures")),
            }
        } else {
            pixel_format(desc.format).ok_or(ExecError::UnsupportedFormat {
                op,
                format: desc.format,
            })?
        };
        // Metal renders to neither block-compressed nor alpha-only formats, and views
        // never cross between compressed and uncompressed storage.
        if kind == ViewKind::RenderTarget
            && !(format.is_renderable() && texture.format().is_renderable())
        {
            return Err(unsupported("render target view of a non-renderable format"));
        }
        if format.is_compressed() != texture.format().is_compressed() {
            return Err(unsupported(
                "views between block-compressed and other formats",
            ));
        }
        let range = |start: u32, n: u32, max: u32| {
            // D3D's -1 (u32::MAX) = everything from `start`
            let n = if n == u32::MAX {
                max.saturating_sub(start)
            } else {
                n
            };
            match start.checked_add(n) {
                Some(end) if n > 0 && end <= max => Ok(start..end),
                _ => Err(bad("view range")),
            }
        };
        let (all_levels, all_slices) = (texture.levels(), texture.slices());
        let (mip, first) = (desc.mip, desc.first_slice);
        use ViewKind::{DepthStencil as Dsv, RenderTarget as Rtv, ShaderResource as Srv};
        let source = texture.texture_type();
        let ms = TextureType::D2Multisample;
        // A 3D or multisampled texture only takes views of its own dimension, and
        // other textures never take those dimensions.
        let own = match (kind, desc.dimension) {
            (Srv | Rtv, 8) => Some(TextureType::D3),
            (Srv | Rtv, 6) | (Dsv, 5) => Some(ms),
            _ => None,
        };
        if matches!(source, TextureType::D3 | TextureType::D2Multisample) != own.is_some()
            || own.is_some_and(|t| t != source)
        {
            return Err(bad("view dimension does not match the texture"));
        }
        // D3D11_{RTV,SRV}_DIMENSION_TEXTURE2D(ARRAY) = 4 (5), DSV 3 (4);
        // TEXTURE1D(ARRAY) = 2 (3) for RTVs/SRVs, 1 (2) for DSVs (1D textures are
        // 2D of height 1); SRV TEXTURECUBE = 9, TEXTURE3D = 8 (RTVs too); 2DMS: RTV/SRV
        // 6, DSV 5.
        //
        // RTVs/DSVs render to `layers`: a 3D RTV is a 3D view of its mip level plus the
        // depth planes FirstWSlice..+WSize (arrive in first_slice/slices; -1 = to the
        // end) selected per attachment (depthPlane); an array RTV/DSV of several slices
        // is a 2D array view of them, rendered layered (the vertex shader's
        // SV_RenderTargetArrayIndex picks one; without it, the first).
        let mut layers = Layers::SINGLE;
        let (ty, levels, slices) = match (kind, desc.dimension) {
            (Srv, 8) => (source, range(mip, desc.mip_levels, all_levels)?, 0..1),
            (Rtv, 8) => {
                let levels = range(mip, 1, all_levels)?;
                let planes = range(first, desc.slices, texture.level_extent(mip).2)?;
                layers = Layers {
                    first: planes.start,
                    count: planes.end - planes.start,
                };
                (source, levels, 0..1)
            }
            (_, _) if own.is_some() => (source, 0..1, 0..1),
            (Rtv, 4 | 2) | (Dsv, 3 | 1) => (TextureType::D2, range(mip, 1, all_levels)?, 0..1),
            (Rtv, 5 | 3) | (Dsv, 4 | 2) => {
                let s = range(first, desc.slices, all_slices)?;
                let levels = range(mip, 1, all_levels)?;
                if s.len() == 1 {
                    (TextureType::D2, levels, s)
                } else {
                    layers.count = s.end - s.start;
                    (TextureType::D2Array, levels, s)
                }
            }
            (Srv, 2 | 4) => (
                TextureType::D2,
                range(mip, desc.mip_levels, all_levels)?,
                0..1,
            ),
            (Srv, 3 | 5) => (
                TextureType::D2Array,
                range(mip, desc.mip_levels, all_levels)?,
                range(first, desc.slices, all_slices)?,
            ),
            (Srv, 9) => (
                TextureType::Cube,
                range(mip, desc.mip_levels, all_levels)?,
                range(0, 6, all_slices)?,
            ),
            // TEXTURECUBEARRAY: First2DArrayFace and NumCubes x 6 faces (recorder).
            (Srv, 10) if desc.slices != u32::MAX && desc.slices.is_multiple_of(6) => (
                TextureType::CubeArray,
                range(mip, desc.mip_levels, all_levels)?,
                range(first, desc.slices, all_slices)?,
            ),
            (Srv, 7) | (Rtv, 7) | (Dsv, 6) => {
                return Err(unsupported("multisampled texture array views"));
            }
            _ => return Err(unsupported("view dimension")),
        };
        // D3D's X8 formats: shaders read alpha as 1 (Metal stores BGRA8).
        let view_format = match desc.format {
            dxgi::UNKNOWN => tex_format,
            f => f,
        };
        if kind != Srv && formats::is_rotated_4444(view_format) {
            return Err(unsupported("B4G4R4A4 render target views"));
        }
        let format_swizzle = if kind == Srv && formats::is_x8(view_format) {
            [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::One]
        } else if kind == Srv && formats::is_rotated_4444(view_format) {
            [Swizzle::Green, Swizzle::Blue, Swizzle::Alpha, Swizzle::Red]
        } else if stencil {
            // D3D reads stencil in green (X24_TYPELESS_G8_UINT), Metal in red
            [Swizzle::Zero, Swizzle::Red, Swizzle::Zero, Swizzle::One]
        } else {
            NO_SWIZZLE
        };
        // Metal makes no swizzled views of depth/stencil formats (newTextureView returns
        // nil; tests/views.rs depth_srvs_take_component_mappings): the mapping is ignored and
        // their SRVs read what Metal's depth sampling returns, (d, d, d, 1). Stencil views are
        // integer colour views, swizzled like any other.
        let app_swizzle = app_swizzle.filter(|_| {
            let depth = texture.format().is_depth() && !stencil;
            if depth && crate::shader::profiling() {
                eprintln!("vmmate-gpu: view {id}: component mapping of a depth view ignored");
            }
            !depth
        });
        let swizzle = match app_swizzle {
            Some(s) => compose_swizzle(format_swizzle, s),
            None => format_swizzle,
        };
        let reinterprets = format != texture.format() || swizzle != NO_SWIZZLE;
        let needs = if lean_views() {
            texture.format().needs_format_view(format)
        } else {
            reinterprets
        };
        if lazy_ds && stencil {
            // Promote lazy `Depth32Float` → `Depth32FloatStencil8` with `PIXEL_FORMAT_VIEW` in one
            // shot now that every format/dimension/range check has succeeded.
            texture = self.upgrade_depth_stencil_arc(
                op,
                texture,
                vmmate_gpucmd::lazydepth::UpgradeReason::StencilSrv,
                true,
            )?;
        } else if needs
            && !texture.usage().contains(TextureUsage::PIXEL_FORMAT_VIEW)
            && (!texture.format().is_depth() || stencil)
            && format.bytes_per_pixel() == texture.format().bytes_per_pixel()
        {
            if texture.is_placed() {
                // only with VMMATE_TBDR_SPEC (`tbdr`) and only for a texture that is no
                // render target or UAV: the copy leaves the heap (no aliasing)
                static SAID: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!(
                        "vmmate-gpu tbdr spec: placed texture {} ({:?}) made without pixel-format views needs one (view {id}): recreated outside its heap",
                        desc.resource,
                        texture.format()
                    );
                }
            }
            texture = self.upgrade_texture(op, desc.resource)?;
        }
        let whole = !reinterprets
            && ty == texture.texture_type()
            && levels == (0..all_levels)
            && slices == (0..all_slices);
        let spec = (!whole).then_some(ViewSpec {
            format,
            ty,
            levels,
            slices,
            swizzle,
        });
        let view = make(&texture, spec.as_ref()).map_err(|e| {
            if crate::shader::profiling() {
                eprintln!(
                    "vmmate-gpu: view {id} of texture {} (DXGI {tex_format}): {e}",
                    desc.resource
                );
            }
            bad("view type, range or format")
        })?;
        self.layer_zc.note_view(desc.resource, id);
        self.objects.insert(
            id,
            Object::View(View {
                kind,
                resource: desc.resource,
                texture: view,
                parent: texture,
                spec,
                layers,
                addr: None,
                // D24_UNORM_S8_UINT / D16_UNORM, or the resource's own format
                depth_unorm: match (
                    kind,
                    if desc.format == 0 {
                        tex_format
                    } else {
                        desc.format
                    },
                ) {
                    (ViewKind::DepthStencil, 44 | 45) => 16_777_215,
                    (ViewKind::DepthStencil, 55) => 65_535,
                    _ => 0,
                },
            }),
        );
        self.n12_view(id, desc.resource);
        Ok(())
    }

    /// Recreates texture `id` with pixel-format-view usage (see the module docs) and
    /// returns the new texture.
    pub(crate) fn upgrade_texture(&mut self, op: u16, id: u32) -> Result<Arc<Texture>, ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        let (old, dxgi_format) = self.texture(op, id)?;
        // a reserved texture has every view usage from the start; a dense copy would lose
        // its mappings (and take its full size)
        if old.is_sparse() {
            return Err(ExecError::Unsupported {
                op,
                what: "a view a reserved texture was not made for",
            });
        }
        if crate::shader::profiling() {
            let (w, h, _) = old.level_extent(0);
            eprintln!(
                "vmmate-gpu: texture {id} ({w}x{h}, format {:?}, {} samples) gets pixel-format views (no lossless compression)",
                old.format(),
                old.samples()
            );
        }
        // the copy reads `old`: the speculation policy must see it (a store of it predicted
        // dead is read here)
        self.spec_read_parent(&old, op);
        let mut d = old.desc();
        d.usage = d.usage | TextureUsage::PIXEL_FORMAT_VIEW;
        let new = Arc::new(self.device.new_texture(&d).map_err(metal)?);
        // Same format and sample count: a plain blit per subresource, ordered after the
        // work that wrote `old` (an open pass ends here and resumes with Load).
        self.note_break(crate::tbdr::BreakCause::CopyBlit);
        let blit = self.command_buffer().blit();
        for slice in 0..old.slices() {
            for level in 0..old.levels() {
                let b = ((0, 0, 0), old.level_extent(level));
                blit.copy_texture(&old, (level, slice), b, &new, (level, slice), (0, 0, 0))
                    .map_err(metal)?;
            }
        }
        self.swap_texture(op, id, &old, &new, dxgi_format, None)?;
        self.stats.texture_upgrades += 1;
        Ok(new)
    }

    /// Promotes a lazy `Depth32Float` texture (`VMMATE_GPU_LAZY_DEPTH=1`) in place
    /// to `Depth32FloatStencil8`, preserving every mip/slice depth value bit-for-bit and
    /// initializing the stencil plane from the tracked clear values.
    ///
    /// Ordering & hazard invariants:
    /// 1. `spec_read_parent(&old)` revives any lingering TB2 speculative depth store, and any
    ///    open/lingering render encoder ends via `end_encoder_mid_pass()` (reviving predicted
    ///    stores on every attachment of the active encoder) with `prev_pass`, `linger`, and
    ///    `blind_pass` reset. Whenever an open/merged pass's encoder was ended, all of
    ///    `self.pass`'s load actions (`loads`, `depth_load`, `stencil_load`) become `Load::Load`
    ///    so reopening preserves prior draws even when `old` is unrelated to `self.pass`.
    /// 2. Any pending `held_clears` targeting `old` flush next (writing depth into `old` only
    ///    after any open encoder ended cleanly via `end_encoder_mid_pass()`), and `held_discards`
    ///    targeting `old` are cleared.
    /// 3. `new` uses `new_texture_ordered` when `self.untracked` (G1) is on; temporary staging
    ///    buffers `depth_buf` and `stencil_buf` use tracked `new_buffer` (matching `transfer.rs`,
    ///    avoiding `untracked::registry()` leaks while Metal tracks staging hazards and
    ///    `BlitEncoder::order()` orders G1 untracked `old` reads and `new` writes).
    /// 4. Every repointed view texture on `new` is pre-built in a fallible read-only scan of
    ///    `self.objects` before encoding blits or mutating any executor state, so any `make()`
    ///    failure leaves `lazy_depth`, `self.objects`, bindings, and `self.pass` untouched.
    /// 5. Once all fallible allocations, view creations, and blits succeed, commit is infallible:
    ///    remove `pid` from `lazy_depth`, apply the pre-built views and texture swaps, repoint
    ///    descriptor heaps, graphics/compute bindings, `self.tbdr`, `self.pass`, and `self.n12`,
    ///    bump `clear_elide`'s epoch, force `p.stencil_load = Load::Load` if `self.pass` targets
    ///    `new`, call `spec_forget_id(pid)`, and set `bind.pipe_dirty = true`.
    pub(crate) fn upgrade_depth_stencil_arc(
        &mut self,
        op: u16,
        old: Arc<Texture>,
        reason: vmmate_gpucmd::lazydepth::UpgradeReason,
        with_pfv: bool,
    ) -> Result<Arc<Texture>, ExecError> {
        let pid = crate::tbdr::spec_id(&old);
        let Some(entry) = self.tbdr.lazy_depth.entry(pid).cloned() else {
            return Ok(old);
        };
        let metal = |msg| ExecError::Metal { op, msg };
        // 1. Realize any deferred G-COVER Load::Clear on an unopened pass before promoting
        //    so depth/colour clears land on `old` before the upgrade blit copies `old -> new`
        //    (no-op when VMMATE_TBDR_COVER is off). Then revive TB2 speculative depth stores,
        //    and end any active or lingering render encoder BEFORE flushing held clears (so
        //    `end_encoder_mid_pass` revives predicted stores on every attachment of the open
        //    encoder).
        if self.has_deferred_pass_clears() {
            self.open_pass();
        }
        let ended_open = self.encoder_open();
        self.spec_read_parent(&old, op);
        if self.encoder_open() {
            self.note_break(crate::tbdr::BreakCause::CopyBlit);
            self.end_encoder_mid_pass();
        }
        self.prev_pass = None;
        self.linger = false;
        self.tbdr.blind_pass = 0;
        // If an opened/merged pass's encoder was ended, every attachment must reload on reopen
        // even when `old` is an unrelated texture (merged passes set `opened = true` without
        // running `open_pass`, so `Load::DontCare` may still sit on `self.pass`), and G-COVER
        // masks must be cleared so the reopened pass never applies cover DontCare.
        if let Some(p) = self.pass.as_mut()
            && (ended_open || p.opened)
        {
            p.loads = [vmmate_metal::Load::Load; crate::COLOR_SLOTS];
            p.depth_load = vmmate_metal::Load::Load;
            p.stencil_load = vmmate_metal::Load::Load;
            p.cover_load_mask = 0;
            p.cover_applied_mask = 0;
            p.cover_pending = None;
            p.first_draw_checked = true;
        }

        // 2. Flush any held depth clears targeting `old` so depth contents are up to date before
        //    we copy them out; drop any held discards targeting `old`.
        if self
            .held_clears
            .iter()
            .any(|c| Arc::ptr_eq(&c.parent, &old))
        {
            let (now, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held_clears)
                .into_iter()
                .partition(|c| Arc::ptr_eq(&c.parent, &old));
            self.held_clears = now;
            self.flush_clears_with(crate::tbdr::FlushClass::Other);
            self.held_clears = keep;
        }
        self.tbdr
            .held_discards
            .retain(|d| !Arc::ptr_eq(&d.parent, &old));

        // 3. Allocate `Depth32FloatStencil8`, pre-build every repointed view texture (fallible,
        //    read-only on `self.objects`), and allocate tracked staging buffers (matching
        //    `transfer.rs`; avoids `untracked::registry()` leaks on ephemeral `Buffer` drops).
        let mut d = old.desc();
        d.format = PixelFormat::Depth32FloatStencil8;
        if with_pfv {
            d.usage = d.usage | TextureUsage::PIXEL_FORMAT_VIEW;
        }
        let new = Arc::new(if self.untracked {
            self.device.new_texture_ordered(&d).map_err(metal)?
        } else {
            self.device.new_texture(&d).map_err(metal)?
        });
        let mut tex_ids: Vec<u32> = Vec::new();
        let mut prebuilt_views: Vec<(u32, Arc<Texture>, Option<ViewSpec>)> = Vec::new();
        for (&oid, obj) in &self.objects {
            match obj {
                Object::Texture(t, _) if Arc::ptr_eq(t, &old) => tex_ids.push(oid),
                Object::View(v)
                | Object::Uav(crate::compute::Uav {
                    target: crate::compute::UavTarget::Texture(v),
                    ..
                }) if Arc::ptr_eq(&v.parent, &old) => {
                    let next_spec = v.spec.clone().map(|mut s| {
                        if old.format() != new.format() && s.format == old.format() {
                            s.format = new.format();
                        }
                        s
                    });
                    let tex = make(&new, next_spec.as_ref()).map_err(metal)?;
                    prebuilt_views.push((oid, tex, next_spec));
                }
                _ => {}
            }
        }
        let (w0, h0, _) = old.level_extent(0);
        let max_px = (w0 as usize).saturating_mul(h0 as usize);
        let depth_len = max_px.saturating_mul(4);
        let depth_buf = self.device.new_buffer(depth_len).map_err(metal)?;
        let stencil_buf = self.device.new_buffer(max_px).map_err(metal)?;

        // 4. Copy every subresource's depth aspect and initialize its stencil aspect in order.
        let blit = self.command_buffer().blit();
        let mut last_stencil_fill: Option<(u8, usize)> = None;
        for slice in 0..old.slices() {
            for level in 0..old.levels() {
                let (w, h, z) = old.level_extent(level);
                let whole = ((0, 0, 0), (w, h, z));
                let px = (w as usize).saturating_mul(h as usize);
                let dp = (w as usize * 4, px * 4);
                let sp = (w as usize, px);
                blit.copy_box_to_buffer(&old, level, slice, whole, &depth_buf, 0, dp)
                    .map_err(metal)?;
                blit.copy_buffer_to_aspect(
                    &depth_buf,
                    0,
                    dp,
                    &new,
                    vmmate_metal::Aspect::Depth,
                    (level, slice),
                    whole,
                )
                .map_err(metal)?;
                let s_val = entry.stencil_at(level, slice);
                if last_stencil_fill.is_none_or(|(val, filled)| val != s_val || filled < px) {
                    blit.fill_buffer(&stencil_buf, 0, px, s_val)
                        .map_err(metal)?;
                    last_stencil_fill = Some((s_val, px));
                }
                blit.copy_buffer_to_aspect(
                    &stencil_buf,
                    0,
                    sp,
                    &new,
                    vmmate_metal::Aspect::Stencil,
                    (level, slice),
                    whole,
                )
                .map_err(metal)?;
            }
        }

        // 5. Infallible atomic commit: every fallible allocation, view creation, and blit succeeded.
        let _ = self.tbdr.lazy_depth_take_for_upgrade(pid, reason);
        let mut pairs = Vec::with_capacity(1 + prebuilt_views.len());
        pairs.push((old.clone(), new.clone()));
        let mut remade = Vec::with_capacity(tex_ids.len() + prebuilt_views.len());
        for oid in tex_ids {
            if let Some(Object::Texture(t, _)) = self.objects.get_mut(&oid) {
                *t = new.clone();
                remade.push(oid);
            }
        }
        for (oid, tex, next_spec) in prebuilt_views {
            if let Some(
                Object::View(v)
                | Object::Uav(crate::compute::Uav {
                    target: crate::compute::UavTarget::Texture(v),
                    ..
                }),
            ) = self.objects.get_mut(&oid)
            {
                v.spec = next_spec;
                let prev = std::mem::replace(&mut v.texture, tex.clone());
                v.parent = new.clone();
                pairs.push((prev, tex));
                remade.push(oid);
            }
        }
        self.tbdr.clear_elide_swap(&old, &new);
        for oid in remade {
            self.n12_remade(oid);
        }
        self.repoint_texture_refs(&pairs);
        // `new`'s stencil plane is already initialized from the tracked clear values (including
        // any inline `BeginPass` `stencil_load = Clear(s)` that `BeginPass` folded into
        // `Load::DontCare`). Force `Load::Load` on `self.pass` if it targets `new` so opening an
        // un-opened pass on `new` never discards `new`'s initialized stencil plane.
        if let Some(p) = self.pass.as_mut()
            && p.depth_parent
                .as_ref()
                .is_some_and(|dp| Arc::ptr_eq(dp, &new))
        {
            p.stencil_load = vmmate_metal::Load::Load;
        }
        self.tbdr.spec_forget_id(pid);
        self.bind.pipe_dirty = true;
        self.stats.lazy_depth_upgrades += 1;
        Ok(new)
    }

    /// Before a draw (`exec.rs::draw`, `mesh12.rs::dispatch_mesh`): if the bound depth attachment
    /// is still an un-upgraded lazy `Depth32Float` texture and the current depth-stencil state
    /// enables stencil, promote it to `Depth32FloatStencil8` in place before pipeline lookup and
    /// encoder reopen.
    pub(crate) fn lazy_depth_check_draw(&mut self, op: u16) -> Result<(), ExecError> {
        if self.tbdr.lazy_depth.is_empty() {
            return Ok(());
        }
        let needs_stencil = self
            .bind
            .state
            .as_ref()
            .is_some_and(|st| st.depth_stencil.desc().stencil.is_some());
        if !needs_stencil {
            return Ok(());
        }
        let Some(parent) = self
            .pass
            .as_ref()
            .and_then(|p| p.depth_parent.as_ref())
            .cloned()
        else {
            return Ok(());
        };
        if !self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(&parent)) {
            return Ok(());
        }
        self.upgrade_depth_stencil_arc(
            op,
            parent,
            vmmate_gpucmd::lazydepth::UpgradeReason::StencilDraw,
            false,
        )?;
        Ok(())
    }

    /// The views and UAVs cut from `tex` (zero-copy presents' view index, present.rs `ZeroCopy`).
    pub(crate) fn views_of(&self, tex: &Arc<Texture>) -> Vec<u32> {
        self.objects
            .iter()
            .filter(|(_, obj)| cut_from(obj).is_some_and(|p| Arc::ptr_eq(p, tex)))
            .map(|(&id, _)| id)
            .collect()
    }

    /// Points texture `id`, every view and UAV cut from `old`, the descriptor heaps, the
    /// bindings and the open pass at `new` (same size, format and subresources). `views`: the
    /// only objects that may be cut from `old` (zero-copy presents' index, no scan of every
    /// object), pruned of those that are not (destroyed, their id reused).
    pub(crate) fn swap_texture(
        &mut self,
        op: u16,
        id: u32,
        old: &Arc<Texture>,
        new: &Arc<Texture>,
        dxgi_format: u32,
        views: Option<ViewIndex<'_>>,
    ) -> Result<(), ExecError> {
        let metal = |msg| ExecError::Metal { op, msg };
        // The texture and every view cut from it, old -> new.
        let mut pairs = vec![(old.clone(), new.clone())];
        // the ids pointed at `new` so far: the native side remakes its entries of them
        let mut remade = vec![id];
        let mut failed = None;
        match views {
            Some(ViewIndex { ids, made, to }) => {
                let mut kept = Vec::with_capacity(ids.len());
                for &v in ids.iter() {
                    let Some(obj) = self.objects.get_mut(&v) else {
                        continue;
                    };
                    let cached = made.get(&(v, to)).cloned();
                    match repoint(obj, old, new, &mut pairs, cached) {
                        Ok(Some(t)) => {
                            made.insert((v, to), t);
                            kept.push(v);
                            remade.push(v);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            failed = Some(metal(e));
                            break;
                        }
                    }
                }
                if failed.is_none() {
                    *ids = kept;
                }
            }
            None => {
                for (&oid, obj) in self.objects.iter_mut() {
                    let moved = match obj {
                        Object::Texture(t, _) if Arc::ptr_eq(t, old) => {
                            *t = new.clone();
                            true
                        }
                        _ => match repoint(obj, old, new, &mut pairs, None) {
                            Ok(t) => t.is_some(),
                            Err(e) => {
                                failed = Some(metal(e));
                                break;
                            }
                        },
                    };
                    if moved {
                        remade.push(oid);
                    }
                }
            }
        }
        // `id` itself, or a view listed twice, comes back once
        let mut seen = std::collections::HashSet::new();
        remade.retain(|oid| seen.insert(*oid));
        self.tbdr.clear_elide_swap(old, new);
        self.tbdr.lazy_depth_repoint(old, new);
        if let Some(e) = failed {
            // what was already pointed at `new` is native-list visible too
            for oid in remade {
                self.n12_remade(oid);
            }
            return Err(e);
        }
        self.objects
            .insert(id, Object::Texture(new.clone(), dxgi_format));
        for oid in remade {
            self.n12_remade(oid);
        }
        // Bindings and the open pass hold their own references.
        self.repoint_texture_refs(&pairs);
        Ok(())
    }

    /// Repoints descriptor heaps, graphics/compute bindings, TBDR trackers, and the active
    /// render pass from each `from` texture/view in `pairs` to its replacement `to`
    /// (shared by [`Self::upgrade_depth_stencil_arc`] and [`Self::swap_texture`]; 880 row 921 N1).
    fn repoint_texture_refs(&mut self, pairs: &[(Arc<Texture>, Arc<Texture>)]) {
        for (from, to) in pairs {
            self.heaps_replace_texture(from, to);
            self.bind.replace_texture(from, to);
            for t in self.tbdr.ps_uavs.iter_mut().flatten() {
                if Arc::ptr_eq(t, from) {
                    *t = to.clone();
                }
            }
            self.cs_replace_texture(from, to);
            self.tbdr.replace_texture(from, to);
            if let Some(p) = &mut self.pass {
                for t in p.targets.iter_mut().flatten() {
                    if Arc::ptr_eq(t, from) {
                        *t = to.clone();
                    }
                }
                for t in p.parents.iter_mut().flatten() {
                    if Arc::ptr_eq(t, from) {
                        *t = to.clone();
                    }
                }
                if p.depth.as_ref().is_some_and(|t| Arc::ptr_eq(t, from)) {
                    p.depth = Some(to.clone());
                }
                if p.depth_parent
                    .as_ref()
                    .is_some_and(|t| Arc::ptr_eq(t, from))
                {
                    p.depth_parent = Some(to.clone());
                }
            }
        }
    }

    /// perf-quickwins (docs/designs/perf-quickwins.md 1.3): the `HOT_CPU_UPLOADS`th CPU upload
    /// that rewrites all of a single-subresource 2D texture recreates it without GPU-optimised
    /// contents, so later uploads are strided copies instead of lossless compression on the
    /// CPU (SDL2's D3D9 streaming textures: POOL_DEFAULT, usage 0, updated every frame). Only
    /// whole-texture uploads flip: the new texture needs no copy, since the upload that follows
    /// is its only content (a queued blit could otherwise land after an idle-GPU CPU upload).
    /// Returns the texture to upload into.
    pub(crate) fn cpu_hot(
        &mut self,
        op: u16,
        id: u32,
        t: Arc<Texture>,
        (level, slice): (u32, u32),
        b: vmmate_metal::TexBox,
    ) -> Result<Arc<Texture>, ExecError> {
        if t.cpu_optimized()
            || t.storage() != StorageMode::Shared
            || t.levels() != 1
            || t.slices() != 1
            || t.samples() != 1
            || t.texture_type() != TextureType::D2
            || t.format().is_depth()
            // UAVs are written by the GPU too (render targets and depth: no `cpu_uploads` entry)
            || t.usage().0 & TextureUsage::SHADER_WRITE.0 != 0
            || (level, slice) != (0, 0)
            || b != ((0, 0, 0), t.level_extent(0))
        {
            return Ok(t);
        }
        // an IOSurface plane (`import_surface`): a recreated texture would leave the surface
        // the decoder keeps writing
        if self.surface_uses.contains_key(&id) {
            return Ok(t);
        }
        // only textures `create_texture` marked eligible are counted
        let Some(n) = self.cpu_uploads.get_mut(&id) else {
            return Ok(t);
        };
        *n = n.saturating_add(1);
        if *n < HOT_CPU_UPLOADS {
            return Ok(t);
        }
        self.cpu_uploads.remove(&id);
        let (old, dxgi_format) = self.texture(op, id)?;
        if !Arc::ptr_eq(&old, &t) {
            return Ok(t);
        }
        let mut d = old.desc();
        d.cpu_optimized = true;
        let new = match self.device.new_texture(&d) {
            Ok(tex) => Arc::new(tex),
            Err(_) => return Ok(t), // keep the compressed one
        };
        if crate::shader::profiling() {
            let (w, h, _) = old.level_extent(0);
            eprintln!(
                "vmmate-gpu: texture {id} ({w}x{h}, format {:?}) is rewritten by the CPU: recreated without GPU-optimised contents",
                old.format()
            );
        }
        self.swap_texture(op, id, &old, &new, dxgi_format, None)?;
        self.stats.texture_linear_flips += 1;
        Ok(new)
    }
}

/// Whole-texture CPU uploads before `cpu_hot` flips a texture linear: a static texture is
/// uploaded once (twice for a reset-and-reload), a streaming one every frame.
pub(crate) const HOT_CPU_UPLOADS: u8 = 4;

/// The texture a view or texture UAV was cut from.
fn cut_from(obj: &Object) -> Option<&Arc<Texture>> {
    match obj {
        Object::View(v)
        | Object::Uav(crate::compute::Uav {
            target: crate::compute::UavTarget::Texture(v),
            ..
        }) => Some(&v.parent),
        _ => None,
    }
}

/// Zero-copy presents' view index for [`Executor::swap_texture`] (present.rs `ZeroCopy`): the
/// views and UAVs cut from the id's texture, and the views already made of ring texture `to`
/// (by view id and ring index; emptied whenever a view of the id is made).
pub(crate) struct ViewIndex<'a> {
    pub(crate) ids: &'a mut Vec<u32>,
    pub(crate) made: &'a mut std::collections::HashMap<(u32, usize), Arc<Texture>>,
    pub(crate) to: usize,
}

/// Points `obj`, a view or UAV cut from `old`, at `new` (its texture remade, or `cached`: the
/// same view of `new` made before), the replaced textures into `pairs`. Returns the view's new
/// texture; None: `obj` is not cut from `old`.
fn repoint(
    obj: &mut Object,
    old: &Arc<Texture>,
    new: &Arc<Texture>,
    pairs: &mut Vec<(Arc<Texture>, Arc<Texture>)>,
    cached: Option<Arc<Texture>>,
) -> Result<Option<Arc<Texture>>, String> {
    let v = match obj {
        Object::View(v)
        | Object::Uav(crate::compute::Uav {
            target: crate::compute::UavTarget::Texture(v),
            ..
        }) if Arc::ptr_eq(&v.parent, old) => v,
        _ => return Ok(None),
    };
    let texture = match cached {
        Some(t) => t,
        None => make(new, v.spec.as_ref())?,
    };
    pairs.push((
        std::mem::replace(&mut v.texture, texture.clone()),
        texture.clone(),
    ));
    v.parent = new.clone();
    Ok(Some(texture))
}

/// The view `spec` describes of `parent` (None: `parent` itself).
fn make(parent: &Arc<Texture>, spec: Option<&ViewSpec>) -> Result<Arc<Texture>, String> {
    match spec {
        None => Ok(parent.clone()),
        Some(s) => parent
            .view_swizzled(
                s.format,
                s.ty,
                s.levels.clone(),
                s.slices.clone(),
                s.swizzle,
            )
            .map(Arc::new),
    }
}

/// The app's component mapping (protocol 1.11 `ViewSwizzle`: 0-3 a texel component, 4 zero,
/// 5 one) applied over the format's own swizzle (X8 formats read alpha as one).
pub(crate) fn compose_swizzle(
    format: vmmate_metal::Swizzles,
    app: [u8; 4],
) -> vmmate_metal::Swizzles {
    use vmmate_gpucmd::cmd::swizzle as sw;
    app.map(|c| match c {
        sw::RED..=sw::ALPHA => format[usize::from(c)],
        sw::ZERO => Swizzle::Zero,
        _ => Swizzle::One,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_swizzles_compose_over_the_format_swizzle() {
        use vmmate_gpucmd::cmd::swizzle as sw;
        let x8 = [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::One];
        assert_eq!(compose_swizzle(NO_SWIZZLE, sw::IDENTITY), NO_SWIZZLE);
        assert_eq!(compose_swizzle(x8, sw::IDENTITY), x8);
        // BGRA read as RGBA, alpha of an X8 format still one
        assert_eq!(
            compose_swizzle(x8, [sw::BLUE, sw::GREEN, sw::RED, sw::ALPHA]),
            [Swizzle::Blue, Swizzle::Green, Swizzle::Red, Swizzle::One]
        );
        // red broadcast (R8 as luminance) and forced values
        assert_eq!(
            compose_swizzle(NO_SWIZZLE, [sw::RED, sw::RED, sw::RED, sw::ONE]),
            [Swizzle::Red, Swizzle::Red, Swizzle::Red, Swizzle::One]
        );
        assert_eq!(
            compose_swizzle(NO_SWIZZLE, [sw::ZERO, sw::ALPHA, sw::ZERO, sw::ONE]),
            [Swizzle::Zero, Swizzle::Alpha, Swizzle::Zero, Swizzle::One]
        );
    }
}
