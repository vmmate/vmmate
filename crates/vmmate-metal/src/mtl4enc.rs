//! Metal 4 render and compute encoders and the render pass they draw into (the
//! queue, allocator, command buffer and argument table are in mtl4cmd.rs).
//!
//! The encoders bind through argument tables ([`crate::ArgumentTable`]: GPU addresses and
//! resource ids), draw with GPU addresses for index and indirect buffers, and order their
//! own work with barriers: Metal 4 tracks no hazards. Pipelines from
//! [`Device::new_render_pipeline`], [`Device::new_compute_pipeline`] and
//! [`crate::Mtl4Compiler`] all bind here.
//!
//! The compute encoder's copies and fills reuse [`BlitEncoder`]'s checked paths: the
//! `MTL4ComputeCommandEncoder` answers the blit encoder's copy, fill and mip selectors
//! (MTL4ComputeCommandEncoder.h; checked by a GPU test against blit.rs's selectors).

use crate::mtl4cmd::{
    ArgumentTable, CounterHeap, Fence, Mtl4CommandBuffer, RenderStages, Stages,
    TimestampGranularity, Visibility,
};
use crate::{
    BlitEncoder, Buffer, ComputePipeline, CullMode, DepthClip, DepthStencilState, Device, FillMode,
    Id, IndexType, Load, Pool, Primitive, RenderPipeline, Sel, Texture, TextureType,
    VisibilityMode, Winding, release, retain,
};
use std::mem::ManuallyDrop;

/// MTL4RenderEncoderOptions: a render pass split over several encoders (and command buffers
/// committed together in one `commit:count:`, in first/middle/last order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RenderEncoderOptions(pub usize);

impl RenderEncoderOptions {
    pub const NONE: RenderEncoderOptions = RenderEncoderOptions(0);
    /// The pass continues in a later encoder (attachments are not stored here).
    pub const SUSPENDING: RenderEncoderOptions = RenderEncoderOptions(1 << 0);
    /// The pass continues an earlier suspended encoder (attachments are not loaded here).
    pub const RESUMING: RenderEncoderOptions = RenderEncoderOptions(1 << 1);
}

impl std::ops::BitOr for RenderEncoderOptions {
    type Output = RenderEncoderOptions;
    fn bitor(self, o: RenderEncoderOptions) -> RenderEncoderOptions {
        RenderEncoderOptions(self.0 | o.0)
    }
}

/// MTLStoreAction: what an attachment's contents become at the end of the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StoreAction {
    DontCare = 0,
    Store = 1,
    /// Resolve the samples into the attachment's resolve texture; do not store them.
    MultisampleResolve = 2,
    StoreAndMultisampleResolve = 3,
    /// Decided before the encoder ends ([`Mtl4RenderEncoder::set_color_store_action`] and
    /// friends); stored (and resolved, given a resolve texture) when nothing decided.
    Unknown = 4,
}

impl StoreAction {
    fn resolves(self) -> bool {
        matches!(
            self,
            StoreAction::MultisampleResolve | StoreAction::StoreAndMultisampleResolve
        )
    }
}

/// MTLLoadAction: DontCare 0, Load 1, Clear 2.
fn load_action<T>(l: &Load<T>) -> usize {
    match l {
        Load::DontCare => 0,
        Load::Load => 1,
        Load::Clear(_) => 2,
    }
}

/// A single-sampled texture a multisampled attachment resolves into.
#[derive(Clone, Copy)]
pub struct PassResolve<'a> {
    pub texture: &'a Texture,
    pub level: u32,
    /// Array slice, or depth plane of a 3D texture.
    pub slice: u32,
}

/// A colour attachment of a [`Mtl4Pass`].
#[derive(Clone, Copy)]
pub struct PassColor<'a> {
    pub texture: &'a Texture,
    pub level: u32,
    /// Array slice, or depth plane of a 3D texture; the first of [`Mtl4Pass::layers`].
    pub slice: u32,
    pub load: Load,
    pub store: StoreAction,
    /// Needed by the resolving store actions (and kept for a later
    /// [`Mtl4RenderEncoder::set_color_store_action`] of [`StoreAction::Unknown`]).
    pub resolve: Option<PassResolve<'a>>,
}

/// The depth attachment of a [`Mtl4Pass`].
#[derive(Clone, Copy)]
pub struct PassDepth<'a> {
    pub texture: &'a Texture,
    pub level: u32,
    pub slice: u32,
    pub load: Load<f64>,
    pub store: StoreAction,
}

/// The stencil attachment of a [`Mtl4Pass`] (often the depth texture again).
#[derive(Clone, Copy)]
pub struct PassStencil<'a> {
    pub texture: &'a Texture,
    pub level: u32,
    pub slice: u32,
    pub load: Load<u32>,
    pub store: StoreAction,
}

/// An `MTL4RenderPassDescriptor`.
#[derive(Clone, Copy, Default)]
pub struct Mtl4Pass<'a> {
    /// Colour attachment i (None = none at that index); at most 8.
    pub colors: &'a [Option<PassColor<'a>>],
    pub depth: Option<PassDepth<'a>>,
    pub stencil: Option<PassStencil<'a>>,
    /// renderTargetWidth/Height: required for a pass without attachments, else optional.
    pub size: Option<(u32, u32)>,
    /// renderTargetArrayLength: layers from each attachment's slice (0 or 1: not layered).
    pub layers: u32,
    /// defaultRasterSampleCount for a pass without attachments (0: unset).
    pub default_samples: u32,
    /// The visibility result buffer the encoder's [`Mtl4RenderEncoder::set_visibility_result_mode`]
    /// counts into, and whether results accumulate over passes instead of resetting
    /// (MTLVisibilityResultType).
    pub visibility: Option<(&'a Buffer, bool)>,
    /// supportColorAttachmentMapping ([`Mtl4RenderEncoder::set_color_attachment_map`]).
    pub color_attachment_mapping: bool,
}

/// Bit of the stencil attachment, and of the depth one, in a [`Mtl4RenderEncoder`]'s
/// undecided store actions (colour attachments are bits 0-7).
const DEPTH_BIT: u16 = 1 << 8;
const STENCIL_BIT: u16 = 1 << 9;

/// Whether `t` has a level `level` with `count` slices (3D: depth planes of that level) from
/// `slice`.
fn subresource(t: &Texture, level: u32, slice: u32, count: u32, what: &str) -> Result<(), String> {
    if level >= t.levels() {
        return Err(format!("{what}: level {level} of {}", t.levels()));
    }
    let have = if t.texture_type() == TextureType::D3 {
        t.level_extent(level).2
    } else {
        t.slices()
    };
    match slice.checked_add(count.max(1)) {
        Some(end) if end <= have => Ok(()),
        _ => Err(format!("{what}: slices {slice}+{count} of {have}")),
    }
}

impl Mtl4Pass<'_> {
    /// Every attachment, level, slice, format and store action checked before Metal sees them
    /// (Metal raises an exception rather than failing).
    fn check(&self) -> Result<(), String> {
        if self.colors.len() > crate::pipeline::MAX_COLOR_ATTACHMENTS {
            return Err(format!("{} colour attachments", self.colors.len()));
        }
        for (i, c) in self.colors.iter().enumerate() {
            let Some(c) = c else { continue };
            let what = format!("colour {i}");
            if c.texture.format().is_depth() {
                return Err(format!("{what}: depth format {:?}", c.texture.format()));
            }
            subresource(c.texture, c.level, c.slice, self.layers, &what)?;
            match (c.store.resolves(), c.resolve) {
                (true, None) => return Err(format!("{what}: resolve store without a target")),
                (_, Some(r)) => {
                    if c.texture.samples() < 2
                        || r.texture.samples() != 1
                        || r.texture.format() != c.texture.format()
                        || self.layers > 1
                    {
                        return Err(format!(
                            "{what}: resolve of {:?} x{} into {:?} x{}",
                            c.texture.format(),
                            c.texture.samples(),
                            r.texture.format(),
                            r.texture.samples()
                        ));
                    }
                    subresource(r.texture, r.level, r.slice, 1, &format!("{what} resolve"))?;
                }
                (false, None) => {}
            }
        }
        if let Some(d) = &self.depth {
            if !d.texture.format().is_depth() {
                return Err(format!("depth attachment {:?}", d.texture.format()));
            }
            if d.store.resolves() {
                return Err("depth resolve".into());
            }
            subresource(d.texture, d.level, d.slice, self.layers, "depth")?;
        }
        if let Some(s) = &self.stencil {
            if !s.texture.format().has_stencil() {
                return Err(format!("stencil attachment {:?}", s.texture.format()));
            }
            if s.store.resolves() {
                return Err("stencil resolve".into());
            }
            subresource(s.texture, s.level, s.slice, self.layers, "stencil")?;
        }
        let empty = self.colors.iter().all(Option::is_none)
            && self.depth.is_none()
            && self.stencil.is_none();
        if empty && (self.size.is_none() || self.default_samples == 0) {
            return Err("a pass without attachments needs a size and a sample count".into());
        }
        if let Some((w, h)) = self.size
            && (w == 0 || h == 0)
        {
            return Err(format!("render target size {w}x{h}"));
        }
        Ok(())
    }
}

/// MTLClearColor (4 doubles, an HFA in d0-d3).
#[repr(C)]
struct ClearColor([f64; 4]);

/// MTLViewport (passed by reference: 48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct Viewport([f64; 6]);

/// MTLScissorRect.
#[repr(C)]
#[derive(Clone, Copy)]
struct ScissorRect([usize; 4]);

/// MTLSize.
#[repr(C)]
#[derive(Clone, Copy)]
struct MtlSize([usize; 3]);

impl MtlSize {
    fn of(s: [u32; 3]) -> MtlSize {
        MtlSize(s.map(|v| v as usize))
    }
}

/// Most viewports and scissor rects per encoder (Metal's limit, D3D's 16).
pub const MAX_VIEWPORTS: usize = 16;

/// The pass descriptor for `pass` (+1, the caller releases it), and the undecided store
/// actions' bits.
///
/// # Safety
/// `pass` passed [`Mtl4Pass::check`].
unsafe fn pass_descriptor(pass: &Mtl4Pass<'_>) -> (Id, u16) {
    let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let set_isize = msg!(unsafe extern "C" fn(Id, Sel, isize));
    let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
    let set_clear = msg!(unsafe extern "C" fn(Id, Sel, ClearColor));
    let set_f64 = msg!(unsafe extern "C" fn(Id, Sel, f64));
    let set_u32 = msg!(unsafe extern "C" fn(Id, Sel, u32));
    let mut unknown = 0u16;
    // places `a` (an attachment descriptor) on `t`'s level and slice (or depth plane)
    let place = |a: Id, t: &Texture, level: u32, slice: u32, load: usize, store: StoreAction| {
        t.wake();
        // SAFETY: a live attachment descriptor and texture; level and slice checked by
        // Mtl4Pass::check; NSUInteger setters.
        unsafe {
            set_obj(a, sel!("setTexture:"), t.raw());
            set(a, sel!("setLevel:"), level as usize);
            let s = if t.texture_type() == TextureType::D3 {
                sel!("setDepthPlane:")
            } else {
                sel!("setSlice:")
            };
            set(a, s, slice as usize);
            set(a, sel!("setLoadAction:"), load);
            set(a, sel!("setStoreAction:"), store as usize);
        }
    };
    // SAFETY: `new` returns a +1 descriptor (the caller's); attachment descriptors belong to
    // it; indexes are below 8 (checked); textures and the visibility buffer are live.
    unsafe {
        let desc = new(class!("MTL4RenderPassDescriptor"), sel!("new"));
        let atts = get(desc, sel!("colorAttachments"));
        for (i, c) in pass.colors.iter().enumerate() {
            let Some(c) = c else { continue };
            let a = at(atts, sel!("objectAtIndexedSubscript:"), i);
            place(
                a,
                c.texture,
                c.level,
                c.slice,
                load_action(&c.load),
                c.store,
            );
            if let Load::Clear(rgba) = c.load {
                set_clear(a, sel!("setClearColor:"), ClearColor(rgba));
            }
            if let Some(r) = c.resolve {
                r.texture.wake();
                set_obj(a, sel!("setResolveTexture:"), r.texture.raw());
                set(a, sel!("setResolveLevel:"), r.level as usize);
                let s = if r.texture.texture_type() == TextureType::D3 {
                    sel!("setResolveDepthPlane:")
                } else {
                    sel!("setResolveSlice:")
                };
                set(a, s, r.slice as usize);
            }
            if c.store == StoreAction::Unknown {
                unknown |= 1 << i;
            }
        }
        if let Some(d) = &pass.depth {
            let a = get(desc, sel!("depthAttachment"));
            place(
                a,
                d.texture,
                d.level,
                d.slice,
                load_action(&d.load),
                d.store,
            );
            if let Load::Clear(z) = d.load {
                set_f64(a, sel!("setClearDepth:"), z);
            }
            if d.store == StoreAction::Unknown {
                unknown |= DEPTH_BIT;
            }
        }
        if let Some(s) = &pass.stencil {
            let a = get(desc, sel!("stencilAttachment"));
            place(
                a,
                s.texture,
                s.level,
                s.slice,
                load_action(&s.load),
                s.store,
            );
            if let Load::Clear(v) = s.load {
                set_u32(a, sel!("setClearStencil:"), v);
            }
            if s.store == StoreAction::Unknown {
                unknown |= STENCIL_BIT;
            }
        }
        if pass.layers > 1 {
            set(
                desc,
                sel!("setRenderTargetArrayLength:"),
                pass.layers as usize,
            );
        }
        if let Some((w, h)) = pass.size {
            set(desc, sel!("setRenderTargetWidth:"), w as usize);
            set(desc, sel!("setRenderTargetHeight:"), h as usize);
        }
        if pass.default_samples > 0 {
            set(
                desc,
                sel!("setDefaultRasterSampleCount:"),
                pass.default_samples as usize,
            );
        }
        if let Some((b, accumulate)) = pass.visibility {
            set_obj(desc, sel!("setVisibilityResultBuffer:"), b.raw());
            set_isize(
                desc,
                sel!("setVisibilityResultType:"),
                isize::from(accumulate),
            );
        }
        if pass.color_attachment_mapping {
            set_bool(desc, sel!("setSupportColorAttachmentMapping:"), true);
        }
        (desc, unknown)
    }
}

impl Mtl4CommandBuffer {
    /// Begins a render pass (`renderCommandEncoderWithDescriptor:options:`), ending the open
    /// encoder. The pass is checked first; Err leaves no encoder open.
    pub fn render_pass(
        &mut self,
        pass: &Mtl4Pass<'_>,
        options: RenderEncoderOptions,
    ) -> Result<&mut Mtl4RenderEncoder, String> {
        self.check_recording()?;
        pass.check()?;
        self.end_encoding();
        let _pool = Pool::new();
        let make = msg!(unsafe extern "C" fn(Id, Sel, Id, usize) -> Id);
        // SAFETY: the pass passed its check; a recording buffer with no open encoder; the
        // encoder comes back autoreleased and is retained before `_pool` drains; the
        // descriptor is released once the encoder exists (Metal copies what it needs).
        let (enc, unknown) = unsafe {
            let (desc, unknown) = pass_descriptor(pass);
            let e = make(
                self.raw,
                sel!("renderCommandEncoderWithDescriptor:options:"),
                desc,
                options.0,
            );
            release(desc);
            (e, unknown)
        };
        if enc.is_null() {
            let mut fmts = [None; crate::pipeline::MAX_COLOR_ATTACHMENTS];
            let mut samples = pass.default_samples.max(1);
            for (dst, c) in fmts.iter_mut().zip(pass.colors.iter()) {
                if let Some(c) = c {
                    *dst = Some(c.texture.format());
                    samples = samples.max(c.texture.samples());
                }
            }
            let cost = self
                .tile_limits
                .pass_color_cost(&fmts[..pass.colors.len()], samples);
            let base = "renderCommandEncoderWithDescriptor returned nil".to_string();
            let enriched = self.tile_limits.enrich_error(base.clone(), cost);
            return Err(if enriched.len() > base.len() {
                enriched
            } else {
                format!("{base} ({cost})")
            });
        }
        vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
        let resolvable = pass
            .colors
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_some_and(|c| c.resolve.is_some()))
            .fold(0u8, |m, (i, _)| m | 1 << i);
        Ok(self.render.insert(Mtl4RenderEncoder {
            raw: retain(enc),
            unknown,
            resolvable,
            visibility_len: pass.visibility.map_or(0, |(b, _)| b.len()),
            held: [std::ptr::null_mut(); 7],
        }))
    }

    /// The compute encoder (dispatches, copies, fills), opening one (and ending a render pass)
    /// if needed. Consecutive calls return the same encoder until
    /// [`Mtl4CommandBuffer::end_encoding`].
    pub fn compute(&mut self) -> Result<&mut Mtl4ComputeEncoder, String> {
        self.check_recording()?;
        if self.compute.is_none() {
            self.end_encoding();
            let _pool = Pool::new();
            let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            // SAFETY: a recording buffer with no open encoder; the encoder comes back
            // autoreleased and is retained before `_pool` drains.
            let e = unsafe { f(self.raw, sel!("computeCommandEncoder")) };
            if e.is_null() {
                return Err("computeCommandEncoder returned nil".into());
            }
            vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
            let raw = retain(e);
            self.compute = Some(Mtl4ComputeEncoder {
                raw,
                copies: ManuallyDrop::new(BlitEncoder(raw, None)),
                held: [std::ptr::null_mut(); 2],
            });
        }
        Ok(self.compute.as_mut().expect("just opened"))
    }
}

/// The three Metal 4 barriers, on any encoder.
fn barrier(raw: Id, s: Sel, after: Stages, before: Stages, v: Visibility) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize));
    // SAFETY: a live MTL4 encoder; MTLStages and MTL4VisibilityOptions are NSUIntegers.
    unsafe { f(raw, s, after.0, before.0, v.0) }
}

/// An `MTL4RenderCommandEncoder`, owned by its command buffer.
pub struct Mtl4RenderEncoder {
    raw: Id,
    /// Attachments whose store action is still Unknown (colour bits 0-7, DEPTH_BIT,
    /// STENCIL_BIT): stored at the end unless decided.
    unknown: u16,
    /// Colour attachments with a resolve texture (resolving store actions allowed).
    resolvable: u8,
    /// Bytes of the pass's visibility buffer (0: none).
    visibility_len: usize,
    /// +1 on what the encoder reads from the CPU at each draw (Metal 4 retains nothing): the
    /// argument table per render stage bit (0-4), the pipeline (5), the depth-stencil state (6).
    held: [Id; 7],
}

/// Keeps `obj` (+1, or nil) in `slot`, releasing what it held.
fn hold(slot: &mut Id, obj: Id) {
    release(std::mem::replace(slot, retain(obj)));
}

impl Drop for Mtl4RenderEncoder {
    fn drop(&mut self) {
        // Metal requires a final store action before endEncoding: undecided ones store, and
        // resolve when they have a resolve texture (each call below succeeds for exactly the
        // attachments still undecided)
        for i in 0..8 {
            let s = if self.resolvable & (1 << i) != 0 {
                StoreAction::StoreAndMultisampleResolve
            } else {
                StoreAction::Store
            };
            let _ = self.set_color_store_action(i, s);
        }
        let _ = self.set_depth_store_action(StoreAction::Store);
        let _ = self.set_stencil_store_action(StoreAction::Store);
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: every encoder is ended exactly once, then our reference released.
        unsafe { f(self.raw, sel!("endEncoding")) };
        release(self.raw);
        self.held.into_iter().for_each(release);
    }
}

impl Mtl4RenderEncoder {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn set_label(&self, label: &str) {
        crate::set_label(self.raw, label);
    }

    pub fn set_pipeline(&mut self, p: &RenderPipeline) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live encoder and pipeline state.
        unsafe { f(self.raw, sel!("setRenderPipelineState:"), p.raw()) };
        hold(&mut self.held[5], p.raw());
    }

    /// The stages in `stages` read their bindings from `table` (its state at each draw; the
    /// encoder keeps the table alive until it ends).
    pub fn set_argument_table(&mut self, table: &ArgumentTable, stages: RenderStages) {
        for i in 0..5 {
            if stages.0 & (1 << i) != 0 {
                hold(&mut self.held[i], table.raw());
            }
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: a live encoder and table; MTLRenderStages is an NSUInteger.
        unsafe {
            f(
                self.raw,
                sel!("setArgumentTable:atStages:"),
                table.raw(),
                stages.0,
            )
        };
    }

    pub fn set_viewport(&mut self, v: [f32; 6]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Viewport));
        // SAFETY: a live encoder; MTLViewport by value (x, y, w, h, znear, zfar).
        unsafe { f(self.raw, sel!("setViewport:"), Viewport(v.map(f64::from))) };
    }

    /// Viewports 0..n (x, y, w, h, znear, zfar each); at most [`MAX_VIEWPORTS`].
    pub fn set_viewports(&mut self, vs: &[[f32; 6]]) -> Result<(), String> {
        if vs.is_empty() || vs.len() > MAX_VIEWPORTS {
            return Err(format!("{} viewports", vs.len()));
        }
        let v: Vec<Viewport> = vs.iter().map(|v| Viewport(v.map(f64::from))).collect();
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Viewport, usize));
        // SAFETY: a live encoder and `v.len()` viewports that outlive the call.
        unsafe { f(self.raw, sel!("setViewports:count:"), v.as_ptr(), v.len()) };
        Ok(())
    }

    /// The scissor rectangle (x, y, w, h); the caller keeps it inside the render target.
    pub fn set_scissor(&mut self, r: [u32; 4]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, ScissorRect));
        // SAFETY: a live encoder; MTLScissorRect by value.
        unsafe {
            f(
                self.raw,
                sel!("setScissorRect:"),
                ScissorRect(r.map(|v| v as usize)),
            )
        };
    }

    /// Scissor rects 0..n; at most [`MAX_VIEWPORTS`].
    pub fn set_scissors(&mut self, rs: &[[u32; 4]]) -> Result<(), String> {
        if rs.is_empty() || rs.len() > MAX_VIEWPORTS {
            return Err(format!("{} scissor rects", rs.len()));
        }
        let r: Vec<ScissorRect> = rs
            .iter()
            .map(|r| ScissorRect(r.map(|v| v as usize)))
            .collect();
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const ScissorRect, usize));
        // SAFETY: a live encoder and `r.len()` rects that outlive the call.
        unsafe {
            f(
                self.raw,
                sel!("setScissorRects:count:"),
                r.as_ptr(),
                r.len(),
            )
        };
        Ok(())
    }

    fn set_usize(&mut self, s: Sel, v: usize) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize));
        // SAFETY: a live encoder and an NSUInteger enum setter.
        unsafe { f(self.raw, s, v) };
    }

    pub fn set_cull_mode(&mut self, m: CullMode) {
        self.set_usize(sel!("setCullMode:"), m as usize);
    }

    pub fn set_front_facing_winding(&mut self, w: Winding) {
        self.set_usize(sel!("setFrontFacingWinding:"), w as usize);
    }

    pub fn set_triangle_fill_mode(&mut self, m: FillMode) {
        self.set_usize(sel!("setTriangleFillMode:"), m as usize);
    }

    pub fn set_depth_clip_mode(&mut self, m: DepthClip) {
        self.set_usize(sel!("setDepthClipMode:"), m as usize);
    }

    pub fn set_depth_bias(&mut self, bias: f32, slope: f32, clamp: f32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32, f32));
        // SAFETY: a live encoder; three floats.
        unsafe {
            f(
                self.raw,
                sel!("setDepthBias:slopeScale:clamp:"),
                bias,
                slope,
                clamp,
            )
        };
    }

    /// Depth bounds test range (OMSetDepthBounds); false (nothing set) where the GPU has none
    /// ([`crate::depth_test_bounds_supported`]: M2 traps on the call).
    pub fn set_depth_test_bounds(&mut self, dev: &Device, min: f32, max: f32) -> bool {
        if !crate::depth_test_bounds_supported(dev) {
            return false;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32));
        // SAFETY: a live encoder on a GPU with depth bounds (checked above).
        unsafe { f(self.raw, sel!("setDepthTestMinBound:maxBound:"), min, max) };
        true
    }

    /// None: Metal's default state (no depth test, no writes).
    pub fn set_depth_stencil_state(&mut self, s: Option<&DepthStencilState>) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live encoder and a live state or nil (nullable).
        unsafe {
            f(
                self.raw,
                sel!("setDepthStencilState:"),
                s.map_or(std::ptr::null_mut(), DepthStencilState::raw),
            )
        };
        hold(
            &mut self.held[6],
            s.map_or(std::ptr::null_mut(), DepthStencilState::raw),
        );
    }

    pub fn set_stencil_reference(&mut self, v: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u32));
        // SAFETY: a live encoder; uint32_t.
        unsafe { f(self.raw, sel!("setStencilReferenceValue:"), v) };
    }

    pub fn set_stencil_references(&mut self, front: u32, back: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u32, u32));
        // SAFETY: a live encoder; two uint32_t.
        unsafe {
            f(
                self.raw,
                sel!("setStencilFrontReferenceValue:backReferenceValue:"),
                front,
                back,
            )
        };
    }

    pub fn set_blend_color(&mut self, [r, g, b, a]: [f32; 4]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, f32, f32, f32, f32));
        // SAFETY: a live encoder; four floats.
        unsafe {
            f(
                self.raw,
                sel!("setBlendColorRed:green:blue:alpha:"),
                r,
                g,
                b,
                a,
            )
        };
    }

    /// What the following draws count into the pass's visibility buffer at byte `offset`
    /// (8-byte aligned, one 8-byte result inside the buffer).
    pub fn set_visibility_result_mode(
        &mut self,
        mode: VisibilityMode,
        offset: usize,
    ) -> Result<(), String> {
        if mode != VisibilityMode::Disabled
            && (!offset.is_multiple_of(8)
                || offset
                    .checked_add(8)
                    .is_none_or(|e| e > self.visibility_len))
        {
            return Err(format!(
                "visibility offset {offset} outside the pass's {}-byte buffer",
                self.visibility_len
            ));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize));
        // SAFETY: a live encoder; MTLVisibilityResultMode and an offset.
        unsafe {
            f(
                self.raw,
                sel!("setVisibilityResultMode:offset:"),
                mode as usize,
                offset,
            )
        };
        Ok(())
    }

    /// Colour attachment `i`'s final store action, once: only for an attachment begun with
    /// [`StoreAction::Unknown`] (Metal's rule); a resolving action needs the attachment's resolve
    /// texture.
    pub fn set_color_store_action(&mut self, i: usize, s: StoreAction) -> Result<(), String> {
        if i >= 8
            || s == StoreAction::Unknown
            || self.unknown & (1 << i) == 0
            || (s.resolves() && self.resolvable & (1 << i) == 0)
        {
            return Err(format!("store action {s:?} for colour attachment {i}"));
        }
        self.unknown &= !(1 << i);
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize));
        // SAFETY: a live encoder; index below 8; MTLStoreAction.
        unsafe {
            f(
                self.raw,
                sel!("setColorStoreAction:atIndex:"),
                s as usize,
                i,
            )
        };
        Ok(())
    }

    /// The depth attachment's final store action, once (begun with [`StoreAction::Unknown`]).
    pub fn set_depth_store_action(&mut self, s: StoreAction) -> Result<(), String> {
        if s == StoreAction::Unknown || s.resolves() || self.unknown & DEPTH_BIT == 0 {
            return Err(format!("depth store action {s:?}"));
        }
        self.unknown &= !DEPTH_BIT;
        self.set_usize(sel!("setDepthStoreAction:"), s as usize);
        Ok(())
    }

    /// The stencil attachment's final store action, once (begun with [`StoreAction::Unknown`]).
    pub fn set_stencil_store_action(&mut self, s: StoreAction) -> Result<(), String> {
        if s == StoreAction::Unknown || s.resolves() || self.unknown & STENCIL_BIT == 0 {
            return Err(format!("stencil store action {s:?}"));
        }
        self.unknown &= !STENCIL_BIT;
        self.set_usize(sel!("setStencilStoreAction:"), s as usize);
        Ok(())
    }

    /// Maps the fragment outputs (logical colour indexes) onto the pass's attachments (the
    /// pass needs [`Mtl4Pass::color_attachment_mapping`]); None restores the identity.
    pub fn set_color_attachment_map(&mut self, map: Option<&ColorAttachmentMap>) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live encoder and a live map or nil (nullable).
        unsafe {
            f(
                self.raw,
                sel!("setColorAttachmentMap:"),
                map.map_or(std::ptr::null_mut(), |m| m.0),
            )
        };
    }

    /// `instances` instances of `count` vertices from `start`; nothing for an empty draw.
    pub fn draw(
        &mut self,
        p: Primitive,
        start: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    ) {
        if count == 0 || instances == 0 {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize, usize));
        // SAFETY: a live encoder; NSUInteger arguments.
        unsafe {
            f(
                self.raw,
                sel!("drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:"),
                p as usize,
                start as usize,
                count as usize,
                instances as usize,
                base_instance as usize,
            )
        };
    }

    /// An indexed draw reading `count` indices from GPU address `index_address`, whose
    /// `index_len` bytes are the bound index range (reads past it return index 0); nothing for
    /// an empty draw.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferLength:instanceCount:baseVertex:baseInstance:"
    )]
    pub fn draw_indexed(
        &mut self,
        p: Primitive,
        count: u32,
        ty: IndexType,
        index_address: u64,
        index_len: u64,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    ) {
        if count == 0 || instances == 0 {
            return;
        }
        type F =
            unsafe extern "C" fn(Id, Sel, usize, usize, usize, u64, usize, usize, isize, usize);
        let f = msg!(F);
        // SAFETY: a live encoder; NSUInteger/NSInteger arguments and a GPU address the caller
        // keeps resident.
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferLength:instanceCount:baseVertex:baseInstance:"
                ),
                p as usize,
                count as usize,
                ty as usize,
                index_address,
                index_len as usize,
                instances as usize,
                base_vertex as isize,
                base_instance as usize,
            )
        };
    }

    /// A draw whose MTLDrawPrimitivesIndirectArguments (16 bytes, 4-aligned) are at GPU
    /// address `args`.
    pub fn draw_indirect(&mut self, p: Primitive, args: u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, u64));
        // SAFETY: a live encoder; a GPU address the caller keeps resident.
        unsafe {
            f(
                self.raw,
                sel!("drawPrimitives:indirectBuffer:"),
                p as usize,
                args,
            )
        };
    }

    /// An indexed draw whose MTLDrawIndexedPrimitivesIndirectArguments (20 bytes, 4-aligned)
    /// are at GPU address `args`.
    pub fn draw_indexed_indirect(
        &mut self,
        p: Primitive,
        ty: IndexType,
        index_address: u64,
        index_len: u64,
        args: u64,
    ) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, u64, usize, u64));
        // SAFETY: a live encoder; GPU addresses the caller keeps resident.
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawIndexedPrimitives:indexType:indexBuffer:indexBufferLength:indirectBuffer:"
                ),
                p as usize,
                ty as usize,
                index_address,
                index_len as usize,
                args,
            )
        };
    }

    /// `groups` object (or mesh) threadgroups of a mesh pipeline; nothing for an empty grid.
    pub fn draw_mesh_threadgroups(
        &mut self,
        groups: [u32; 3],
        object_threads: [u32; 3],
        mesh_threads: [u32; 3],
    ) {
        if groups.contains(&0) {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize, MtlSize));
        // SAFETY: a live encoder; MTLSize arguments by value.
        unsafe {
            f(
                self.raw,
                sel!("drawMeshThreadgroups:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:"),
                MtlSize::of(groups),
                MtlSize::of(object_threads),
                MtlSize::of(mesh_threads),
            )
        };
    }

    /// A mesh draw whose threadgroup counts (MTLDispatchThreadgroupsIndirectArguments) are at
    /// GPU address `args`.
    pub fn draw_mesh_threadgroups_indirect(
        &mut self,
        args: u64,
        object_threads: [u32; 3],
        mesh_threads: [u32; 3],
    ) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, MtlSize, MtlSize));
        // SAFETY: a live encoder; a GPU address the caller keeps resident; MTLSize by value.
        unsafe {
            f(
                self.raw,
                sel!(
                    "drawMeshThreadgroupsWithIndirectBuffer:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:"
                ),
                args,
                MtlSize::of(object_threads),
                MtlSize::of(mesh_threads),
            )
        };
    }

    /// Work of this queue's earlier encoders in `after` finishes before this pass's `before`
    /// stages (`barrierAfterQueueStages:beforeStages:visibilityOptions:`).
    pub fn barrier_after_queue_stages(&mut self, after: Stages, before: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterQueueStages:beforeStages:visibilityOptions:"),
            after,
            before,
            v,
        );
    }

    /// This pass's `after` stages finish before later encoders' `before` stages
    /// (`barrierAfterStages:beforeQueueStages:visibilityOptions:`).
    pub fn barrier_after_stages(&mut self, after: Stages, before_queue: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterStages:beforeQueueStages:visibilityOptions:"),
            after,
            before_queue,
            v,
        );
    }

    /// Earlier draws' `after` stages in this pass finish before later draws' `before` stages
    /// (`barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:`).
    pub fn barrier_after_encoder_stages(&mut self, after: Stages, before: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:"),
            after,
            before,
            v,
        );
    }

    /// A GPU timestamp into `heap`'s entry `index` after `stage` of the earlier draws.
    pub fn write_timestamp(
        &mut self,
        g: TimestampGranularity,
        stage: RenderStages,
        heap: &CounterHeap,
        index: u32,
    ) -> Result<(), String> {
        heap.check(index, 1)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, isize, usize, Id, usize));
        // SAFETY: a live encoder and timestamp heap; an index inside it (checked above).
        unsafe {
            f(
                self.raw,
                sel!("writeTimestampWithGranularity:afterStage:intoHeap:atIndex:"),
                g as isize,
                stage.0,
                heap.raw(),
                index as usize,
            )
        };
        Ok(())
    }
}

/// An `MTL4ComputeCommandEncoder`, owned by its command buffer.
pub struct Mtl4ComputeEncoder {
    raw: Id,
    /// The same encoder seen as a blit encoder for its checked copies; never dropped (this
    /// encoder ends and releases `raw`).
    copies: ManuallyDrop<BlitEncoder>,
    /// +1 on the bound argument table (0) and pipeline (1), read at each dispatch.
    held: [Id; 2],
}

impl Drop for Mtl4ComputeEncoder {
    fn drop(&mut self) {
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: every encoder is ended exactly once, then our reference released.
        unsafe { f(self.raw, sel!("endEncoding")) };
        release(self.raw);
        self.held.into_iter().for_each(release);
    }
}

impl Mtl4ComputeEncoder {
    pub fn raw(&self) -> Id {
        self.raw
    }

    pub fn set_label(&self, label: &str) {
        crate::set_label(self.raw, label);
    }

    /// Copies, fills and mip generation with [`BlitEncoder`]'s range, box, level and format
    /// checks, encoded here (Blit stage). Successive copies to one destination need an encoder
    /// barrier between them (Metal 4 tracks no hazards). A shared reference, so the encoder
    /// cannot be swapped out of this one.
    pub fn copies(&mut self) -> &mut BlitEncoder {
        &mut self.copies
    }

    pub fn set_pipeline(&mut self, p: &ComputePipeline) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live encoder and pipeline state.
        unsafe { f(self.raw, sel!("setComputePipelineState:"), p.raw()) };
        hold(&mut self.held[1], p.raw());
    }

    /// Dispatches read their bindings from `table` (kept alive until the encoder ends).
    pub fn set_argument_table(&mut self, table: &ArgumentTable) {
        hold(&mut self.held[0], table.raw());
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: a live encoder and table.
        unsafe { f(self.raw, sel!("setArgumentTable:"), table.raw()) };
    }

    /// `groups` threadgroups of `threads` threads; nothing for an empty grid.
    pub fn dispatch_threadgroups(&mut self, groups: [u32; 3], threads: [u32; 3]) {
        if groups.contains(&0) {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize));
        // SAFETY: a live encoder; MTLSize by value.
        unsafe {
            f(
                self.raw,
                sel!("dispatchThreadgroups:threadsPerThreadgroup:"),
                MtlSize::of(groups),
                MtlSize::of(threads),
            )
        };
    }

    /// `grid` threads in threadgroups of `threads` (edge groups partial); nothing for an
    /// empty grid.
    pub fn dispatch_threads(&mut self, grid: [u32; 3], threads: [u32; 3]) {
        if grid.contains(&0) {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, MtlSize, MtlSize));
        // SAFETY: a live encoder; MTLSize by value.
        unsafe {
            f(
                self.raw,
                sel!("dispatchThreads:threadsPerThreadgroup:"),
                MtlSize::of(grid),
                MtlSize::of(threads),
            )
        };
    }

    /// Threadgroup counts (MTLDispatchThreadgroupsIndirectArguments, 12 bytes, 4-aligned) at
    /// GPU address `args`.
    pub fn dispatch_threadgroups_indirect(&mut self, args: u64, threads: [u32; 3]) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64, MtlSize));
        // SAFETY: a live encoder; a GPU address the caller keeps resident.
        unsafe {
            f(
                self.raw,
                sel!("dispatchThreadgroupsWithIndirectBuffer:threadsPerThreadgroup:"),
                args,
                MtlSize::of(threads),
            )
        };
    }

    /// Grid and threadgroup sizes (MTLDispatchThreadsIndirectArguments) at GPU address `args`.
    pub fn dispatch_threads_indirect(&mut self, args: u64) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64));
        // SAFETY: a live encoder; a GPU address the caller keeps resident.
        unsafe { f(self.raw, sel!("dispatchThreadsWithIndirectBuffer:"), args) };
    }

    /// As [`Mtl4RenderEncoder::barrier_after_queue_stages`].
    pub fn barrier_after_queue_stages(&mut self, after: Stages, before: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterQueueStages:beforeStages:visibilityOptions:"),
            after,
            before,
            v,
        );
    }

    /// As [`Mtl4RenderEncoder::barrier_after_stages`].
    pub fn barrier_after_stages(&mut self, after: Stages, before_queue: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterStages:beforeQueueStages:visibilityOptions:"),
            after,
            before_queue,
            v,
        );
    }

    /// Earlier dispatches and copies of this encoder (`after`: Dispatch, Blit) finish before
    /// later ones' `before` stages.
    pub fn barrier_after_encoder_stages(&mut self, after: Stages, before: Stages, v: Visibility) {
        barrier(
            self.raw,
            sel!("barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:"),
            after,
            before,
            v,
        );
    }

    /// A GPU timestamp into `heap`'s entry `index`.
    pub fn write_timestamp(
        &mut self,
        g: TimestampGranularity,
        heap: &CounterHeap,
        index: u32,
    ) -> Result<(), String> {
        heap.check(index, 1)?;
        let f = msg!(unsafe extern "C" fn(Id, Sel, isize, Id, usize));
        // SAFETY: a live encoder and timestamp heap; an index inside it (checked above).
        unsafe {
            f(
                self.raw,
                sel!("writeTimestampWithGranularity:intoHeap:atIndex:"),
                g as isize,
                heap.raw(),
                index as usize,
            )
        };
        Ok(())
    }

    /// Updates `fence` once this encoder's `after` stages complete
    /// (`updateFence:afterEncoderStages:`).
    pub fn update_fence(&mut self, fence: &Fence, after: Stages) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: a live encoder and fence; MTLStages by value.
        unsafe {
            f(
                self.raw,
                sel!("updateFence:afterEncoderStages:"),
                fence.raw(),
                after.0,
            )
        };
    }
}

/// An `MTLLogicalToPhysicalColorAttachmentMap` (fragment output i → attachment j).
pub struct ColorAttachmentMap(Id);

// SAFETY: one owner at a time; not documented as safe for concurrent use, so not Sync.
unsafe impl Send for ColorAttachmentMap {}

impl Drop for ColorAttachmentMap {
    fn drop(&mut self) {
        release(self.0);
    }
}

impl ColorAttachmentMap {
    pub fn new() -> Result<ColorAttachmentMap, String> {
        let c = crate::class("MTLLogicalToPhysicalColorAttachmentMap");
        if c.is_null() {
            return Err("no MTLLogicalToPhysicalColorAttachmentMap (macOS 26+)".into());
        }
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: the class exists (checked above); `new` returns +1 or nil.
        let m = unsafe { new(c, sel!("new")) };
        if m.is_null() {
            return Err("MTLLogicalToPhysicalColorAttachmentMap new failed".into());
        }
        Ok(ColorAttachmentMap(m))
    }

    /// Fragment output `logical` writes attachment `physical` (both below 8).
    pub fn set(&mut self, logical: u32, physical: u32) -> Result<(), String> {
        if logical >= 8 || physical >= 8 {
            return Err(format!("colour map {logical} -> {physical}"));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize));
        // SAFETY: a live map; indexes below 8 (checked above).
        unsafe {
            f(
                self.0,
                sel!("setPhysicalIndex:forLogicalIndex:"),
                physical as usize,
                logical as usize,
            )
        };
        Ok(())
    }

    /// Back to the identity mapping.
    pub fn reset(&mut self) {
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: a live map.
        unsafe { f(self.0, sel!("reset")) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_actions_are_metals() {
        assert_eq!(load_action::<f64>(&Load::DontCare), 0);
        assert_eq!(load_action::<f64>(&Load::Load), 1);
        assert_eq!(load_action(&Load::Clear(1.0)), 2);
        assert!(StoreAction::MultisampleResolve.resolves());
        assert!(StoreAction::StoreAndMultisampleResolve.resolves());
        assert!(!StoreAction::Store.resolves() && !StoreAction::Unknown.resolves());
        assert_eq!(
            (RenderEncoderOptions::SUSPENDING | RenderEncoderOptions::RESUMING).0,
            3
        );
    }

    /// An attachment-less pass needs its size and sample count; nothing else is checked
    /// without textures (texture checks run in the GPU probes, mtl4probe.rs).
    #[test]
    fn empty_passes_need_size_and_samples() {
        assert!(Mtl4Pass::default().check().is_err());
        let p = Mtl4Pass {
            size: Some((8, 8)),
            default_samples: 1,
            ..Mtl4Pass::default()
        };
        assert!(p.check().is_ok());
        assert!(
            Mtl4Pass {
                size: Some((0, 8)),
                ..p
            }
            .check()
            .is_err()
        );
        assert!(
            Mtl4Pass {
                default_samples: 0,
                ..p
            }
            .check()
            .is_err()
        );
        let nine: [Option<PassColor<'_>>; 9] = [None; 9];
        assert!(Mtl4Pass { colors: &nine, ..p }.check().is_err());
    }
}
