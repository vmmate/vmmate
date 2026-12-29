//! The encoder trait the list encoder drives (plan §13.2 M9), shaped after Metal 4's
//! `MTL4CommandBuffer`, `MTL4RenderCommandEncoder` and `MTL4ComputeCommandEncoder` so S1's
//! wrappers implement it call for call, and a mock records the calls for CPU tests.
//!
//! One flat trait covers the three levels (command buffer, render pass, compute encoder): the
//! implementation holds the open encoder. Calling a render method while a compute encoder is open
//! (or the reverse) is a bug in the list encoder; the mock panics on it.
//!
//! Argument tables: the implementation owns one `MTL4ArgumentTable` per encoder kind (render,
//! compute) and binds it at every encoder open (`setArgumentTable:atStages:` with
//! Vertex|Fragment|Object|Mesh, or the compute encoder's). [`Enc12::set_address`] and
//! [`Enc12::set_vertex_buffer`] write the table of the open encoder's kind; the addresses persist
//! across encoders and command buffers of that kind (Metal 4 snapshots the table at each draw), so
//! the list encoder rebinds only what changed. One table serves every render stage because a D3D12
//! graphics root signature is shared by all stages (visibility is applied in the shader).

/// `MTLStages` (MTLCommandEncoder.h).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Stages(pub u64);

impl Stages {
    pub(crate) const NONE: Stages = Stages(0);
    pub(crate) const VERTEX: Stages = Stages(1 << 0);
    pub(crate) const FRAGMENT: Stages = Stages(1 << 1);
    pub(crate) const TILE: Stages = Stages(1 << 2);
    pub(crate) const OBJECT: Stages = Stages(1 << 3);
    pub(crate) const MESH: Stages = Stages(1 << 4);
    pub(crate) const RESOURCE_STATE: Stages = Stages(1 << 26);
    pub(crate) const DISPATCH: Stages = Stages(1 << 27);
    pub(crate) const BLIT: Stages = Stages(1 << 28);
    /// `MTLStageAll` (`NSIntegerMax`).
    pub(crate) const ALL: Stages = Stages(i64::MAX as u64);
    /// Stages that run before rasterisation; a fragment → pre-raster dependency cannot be ordered
    /// inside one TBDR pass (M4).
    pub(crate) const PRE_RASTER: Stages = Stages(1 | (1 << 3) | (1 << 4));
    /// Every stage a render encoder runs.
    pub(crate) const RENDER: Stages = Stages(1 | 2 | (1 << 3) | (1 << 4));
    /// Every stage a compute encoder runs (dispatches, copies, fills).
    pub(crate) const COMPUTE: Stages = Stages((1 << 27) | (1 << 28));
    /// Every stage D3D12 work of ours runs in.
    pub(crate) const GPU: Stages = Stages(1 | 2 | (1 << 3) | (1 << 4) | (1 << 27) | (1 << 28));

    pub(crate) fn intersects(self, o: Stages) -> bool {
        self.0 & o.0 != 0
    }
    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Stages {
    type Output = Stages;
    fn bitor(self, o: Stages) -> Stages {
        Stages(self.0 | o.0)
    }
}

impl std::ops::BitOrAssign for Stages {
    fn bitor_assign(&mut self, o: Stages) {
        self.0 |= o.0;
    }
}

impl std::ops::BitAnd for Stages {
    type Output = Stages;
    fn bitand(self, o: Stages) -> Stages {
        Stages(self.0 & o.0)
    }
}

/// `MTL4VisibilityOptions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Visibility(pub u32);

impl Visibility {
    pub(crate) const NONE: Visibility = Visibility(0);
    /// Flush caches so other stages and the device see the writes.
    pub(crate) const DEVICE: Visibility = Visibility(1 << 0);
    /// Also make aliased (placed, overlapping) resources coherent.
    pub(crate) const ALIAS: Visibility = Visibility((1 << 0) | (1 << 1));
}

/// `MTLVisibilityResultMode`: what the following draws count into the pass's visibility result
/// buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisMode {
    Disabled = 0,
    Counting = 2,
}

/// `MTLLoadAction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadAction {
    DontCare = 0,
    Load = 1,
    Clear = 2,
}

/// `MTLStoreAction`. Passes open with `Unknown` and the list encoder sets the real action
/// before the encoder ends (`set*StoreAction:`), once it knows whether a discard followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreAction {
    DontCare = 0,
    Store = 1,
    Resolve = 2,
    StoreAndResolve = 3,
    Unknown = 4,
}

/// The resources and pipeline objects an implementation works with.
pub(crate) trait Backend12: 'static {
    type Buffer: Send + Sync + 'static;
    type Texture: Send + Sync + 'static;
    type RenderPso: Send + Sync + 'static;
    type ComputePso: Send + Sync + 'static;
    type DepthStencil: Send + Sync + 'static;
    type CounterHeap: Send + Sync + 'static;
}

/// A texture subresource as an attachment or copy end.
pub(crate) struct Sub<'a, B: Backend12> {
    pub tex: &'a B::Texture,
    pub level: u32,
    /// Array slice, or the depth plane of a 3D texture.
    pub slice: u32,
}

impl<B: Backend12> Clone for Sub<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<B: Backend12> Copy for Sub<'_, B> {}

/// One colour attachment of a render pass.
pub(crate) struct ColorAtt<'a, B: Backend12> {
    /// Attachment index (`colorAttachments[index]`).
    pub index: u32,
    pub target: Sub<'a, B>,
    pub load: LoadAction,
    pub store: StoreAction,
    pub clear: [f64; 4],
    /// A multisample resolve destination (store action `Resolve`).
    pub resolve: Option<Sub<'a, B>>,
}

/// The depth or stencil plane of a render pass.
pub(crate) struct DepthAtt<'a, B: Backend12, C> {
    pub target: Sub<'a, B>,
    pub load: LoadAction,
    pub store: StoreAction,
    pub clear: C,
}

/// `MTL4RenderPassDescriptor`.
pub(crate) struct PassDesc<'a, B: Backend12> {
    pub colors: Vec<ColorAtt<'a, B>>,
    pub depth: Option<DepthAtt<'a, B, f64>>,
    pub stencil: Option<DepthAtt<'a, B, u32>>,
    /// `renderTargetWidth/Height`: the pass size when it has no attachment (UAV-only raster).
    pub width: u32,
    pub height: u32,
    /// `defaultRasterSampleCount` for a pass with no attachment.
    pub samples: u32,
    /// `visibilityResultBuffer`, and whether results accumulate over passes
    /// (`MTLVisibilityResultTypeAccumulate`) instead of resetting.
    pub visibility: Option<(&'a B::Buffer, bool)>,
    /// `MTL4RenderEncoderOptionSuspending`: a later encoder resumes this pass.
    pub suspending: bool,
    /// `MTL4RenderEncoderOptionResuming`: this encoder resumes the pass the previous encoder
    /// in submission order suspended (same attachments).
    pub resuming: bool,
}

/// Which attachment a deferred store action is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attachment {
    Color(u32),
    Depth,
    Stencil,
}

/// `MTLPrimitiveType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Prim {
    Point = 0,
    Line = 1,
    LineStrip = 2,
    Triangle = 3,
    TriangleStrip = 4,
}

/// `MTLIndexType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexType {
    U16 = 0,
    U32 = 1,
}

impl IndexType {
    pub(crate) fn size(self) -> u64 {
        match self {
            IndexType::U16 => 2,
            IndexType::U32 => 4,
        }
    }
}

/// `MTLViewport` (D3D12 viewports are f32; the implementation widens to double).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Viewport {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub znear: f32,
    pub zfar: f32,
}

/// `MTLScissorRect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scissor {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// `MTLCullMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Cull {
    #[default]
    None = 0,
    Front = 1,
    Back = 2,
}

/// The rasteriser state Metal keeps on the encoder and D3D12 keeps in the PSO: one call here,
/// `setCullMode`, `setFrontFacingWinding`, `setTriangleFillMode`, `setDepthBias` and
/// `setDepthClipMode` in the implementation.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub(crate) struct Raster {
    pub cull: Cull,
    pub front_ccw: bool,
    pub wireframe: bool,
    pub depth_bias: f32,
    pub slope_scale: f32,
    pub bias_clamp: f32,
    /// D3D12 `DepthClipEnable` (false = clamp).
    pub depth_clip: bool,
}

/// Where a copy reads or writes in a buffer that backs a texture region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BufImage {
    pub offset: u64,
    pub row_pitch: u32,
    pub image_pitch: u32,
}

/// See the module docs. Every method maps to one Metal 4 call or a fixed group of them.
pub(crate) trait Enc12 {
    type B: Backend12;

    /// `beginCommandBufferWithAllocator:` with the job's allocator (the implementation holds it).
    fn begin_buffer(&mut self);
    /// `useResidencySet:` with the device residency set; legal only after begin (forum 840795).
    fn use_residency(&mut self);
    /// `endCommandBuffer`. The implementation keeps the buffer for the job's commit.
    fn end_buffer(&mut self);

    /// `renderCommandEncoderWithDescriptor:` and the render table bind; false if Metal refused.
    fn open_render(&mut self, desc: &PassDesc<'_, Self::B>) -> bool;
    /// `computeCommandEncoder` and the compute table bind; false if Metal refused.
    fn open_compute(&mut self) -> bool;
    /// `endEncoding` on the open encoder.
    fn end_encoder(&mut self);

    /// `barrierAfterQueueStages:beforeStages:visibilityOptions:` on the open encoder: work of
    /// earlier encoders in `after` completes before this encoder's `before` stages.
    fn queue_barrier(&mut self, after: Stages, before: Stages, vis: Visibility);
    /// `barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:` inside the open encoder.
    fn encoder_barrier(&mut self, after: Stages, before: Stages, vis: Visibility);

    /// `setAddress:atIndex:` on the open encoder kind's argument table.
    fn set_address(&mut self, index: u32, addr: u64);
    /// `setAddress:attributeStride:atIndex:` (a vertex buffer with a dynamic stride).
    fn set_vertex_buffer(&mut self, index: u32, addr: u64, stride: u32);
    /// `setSamplerID:atIndex:` on the open encoder kind's argument table: a static sampler the
    /// shader keeps as `[[sampler(index)]]` (vmmate-dxbc `RootBindings::sampler_slots`; the
    /// `constexpr` ones need nothing). `id` is the sampler state's `gpuResourceID`.
    fn set_sampler(&mut self, index: u32, id: u64);

    fn set_render_pso(&mut self, pso: &<Self::B as Backend12>::RenderPso);
    fn set_depth_stencil(&mut self, ds: Option<&<Self::B as Backend12>::DepthStencil>);
    fn set_raster(&mut self, r: &Raster);
    fn set_viewports(&mut self, v: &[Viewport]);
    fn set_scissors(&mut self, s: &[Scissor]);
    fn set_blend_color(&mut self, rgba: [f32; 4]);
    /// `setStencilFrontReferenceValue:backReferenceValue:`.
    fn set_stencil_ref(&mut self, front: u32, back: u32);
    /// `setDepthTestMinBound:maxBound:`.
    fn set_depth_bounds(&mut self, min: f32, max: f32);
    /// `setColorStoreAction:atIndex:` / `setDepthStoreAction:` / `setStencilStoreAction:`.
    fn set_store(&mut self, att: Attachment, action: StoreAction);

    fn draw(&mut self, prim: Prim, start: u32, count: u32, instances: u32, base_instance: u32);
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per Metal parameter"
    )]
    fn draw_indexed(
        &mut self,
        prim: Prim,
        ty: IndexType,
        index_addr: u64,
        index_len: u64,
        count: u32,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    );
    /// `drawPrimitives:indirectBuffer:` (D3D12 and Metal argument layouts are the same).
    fn draw_indirect(&mut self, prim: Prim, args: u64);
    fn draw_indexed_indirect(
        &mut self,
        prim: Prim,
        ty: IndexType,
        index_addr: u64,
        index_len: u64,
        args: u64,
    );
    /// `drawMeshThreadgroups:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:`.
    fn draw_mesh(&mut self, groups: [u32; 3], object_threads: [u32; 3], mesh_threads: [u32; 3]);
    fn draw_mesh_indirect(&mut self, args: u64, object_threads: [u32; 3], mesh_threads: [u32; 3]);

    fn set_compute_pso(&mut self, pso: &<Self::B as Backend12>::ComputePso);
    /// `dispatchThreadgroups:threadsPerThreadgroup:`.
    fn dispatch(&mut self, groups: [u32; 3], threads: [u32; 3]);
    fn dispatch_indirect(&mut self, args: u64, threads: [u32; 3]);

    fn copy_buffer(
        &mut self,
        src: &<Self::B as Backend12>::Buffer,
        src_off: u64,
        dst: &<Self::B as Backend12>::Buffer,
        dst_off: u64,
        len: u64,
    );
    /// `copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:…`.
    fn copy_texture(
        &mut self,
        src: Sub<'_, Self::B>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: Sub<'_, Self::B>,
        dst_origin: [u32; 3],
    );
    fn copy_buffer_to_texture(
        &mut self,
        src: &<Self::B as Backend12>::Buffer,
        layout: BufImage,
        size: [u32; 3],
        dst: Sub<'_, Self::B>,
        dst_origin: [u32; 3],
    );
    fn copy_texture_to_buffer(
        &mut self,
        src: Sub<'_, Self::B>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: &<Self::B as Backend12>::Buffer,
        layout: BufImage,
    );
    /// `fillBuffer:range:value:`.
    fn fill_buffer(&mut self, buf: &<Self::B as Backend12>::Buffer, off: u64, len: u64, value: u8);
    /// `writeTimestampWithGranularity:intoHeap:atIndex:` (render: `…afterStage:…`).
    fn write_timestamp(&mut self, heap: &<Self::B as Backend12>::CounterHeap, index: u32);

    /// `setVisibilityResultMode:offset:` in the open render encoder: the following draws count
    /// into the pass's visibility buffer at byte `offset` (8-byte aligned; Disabled stops).
    fn set_visibility_mode(&mut self, mode: VisMode, offset: u64);
    /// A timestamp, as [`Enc12::write_timestamp`], into the job's own counter heap at its next
    /// free entry; that entry, or None when the job has no counter heap or it is full.
    fn timestamp(&mut self) -> Option<u32>;
    /// Updates the job's timestamp fence once the open compute encoder's work completes
    /// (`updateFence:afterEncoderStages:`), just before it ends; [`Enc12::resolve_timestamps`]
    /// waits for it. The encoder opened after every timestamp it covers (its H1 queue barrier
    /// orders them), or wrote them itself.
    fn stamp_fence(&mut self);
    /// `resolveCounterHeap:withRange:intoBuffer:…`: the job heap's entries `first..first + n`
    /// as 8-byte GPU ticks into `dst` at `offset`, on the GPU timeline, after the last
    /// [`Enc12::stamp_fence`] (Metal orders the resolve after nothing else). Needs no open
    /// encoder.
    fn resolve_timestamps(
        &mut self,
        first: u32,
        n: u32,
        dst: &<Self::B as Backend12>::Buffer,
        offset: u64,
    );
    /// The reduced ratio (num, den) the job's counter heap ticks scale by into the front's
    /// timestamp unit (`list::query::tick_ratio`), None when they are in it already.
    fn stamp_scale(&self) -> Option<(u32, u32)> {
        None
    }
    /// A dry run (the check's null encoder): a list that resumes a pass has no previous list,
    /// so its resume takes its own descriptor instead of the chain's.
    fn dry(&self) -> bool {
        false
    }
}
