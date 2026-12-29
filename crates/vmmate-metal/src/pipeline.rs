//! Render pipeline state: vertex + fragment functions, color attachment formats and the
//! vertex descriptor (the D3D input layout matched to the translated vertex shader's
//! `[[attribute(n)]]` inputs, n = the shader's input register).
//!
//! Slots follow the translator: vertex buffers are buffer(0..15), constant buffers
//! buffer(16 + n), so a layout's buffer index must stay below 16.

use crate::{Device, Function, Id, Pool, Sel, description};
use crate::{PixelFormat, release};

/// MTLVertexFormat (raw value; constants for the formats D3D input layouts use most).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexFormat(pub usize);

impl VertexFormat {
    pub const UCHAR4_NORMALIZED: Self = Self(9);
    pub const SHORT2: Self = Self(16);
    pub const HALF2: Self = Self(25);
    pub const HALF4: Self = Self(27);
    pub const FLOAT: Self = Self(28);
    pub const FLOAT2: Self = Self(29);
    pub const FLOAT3: Self = Self(30);
    pub const FLOAT4: Self = Self(31);
    pub const INT4: Self = Self(35);
    pub const UINT: Self = Self(36);
    pub const UINT4: Self = Self(39);
    pub const UCHAR4_NORMALIZED_BGRA: Self = Self(42);
}

/// One vertex attribute: shader location `[[attribute(location)]]` fetched from
/// vertex buffer `buffer` at byte `offset` within each element.
#[derive(Clone, Copy, Debug)]
pub struct VertexAttribute {
    pub location: u32,
    pub format: VertexFormat,
    pub buffer: u32,
    pub offset: u32,
}

/// Per-buffer layout: element stride and per-vertex or per-instance stepping.
#[derive(Clone, Copy, Debug)]
pub struct VertexLayout {
    pub buffer: u32,
    pub stride: u32,
    /// 0 = per vertex, n > 0 = advance every n instances (D3D InstanceDataStepRate).
    pub instance_step_rate: u32,
}

/// MTLBlendFactor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum BlendFactor {
    Zero = 0,
    One = 1,
    SourceColor = 2,
    OneMinusSourceColor = 3,
    SourceAlpha = 4,
    OneMinusSourceAlpha = 5,
    DestinationColor = 6,
    OneMinusDestinationColor = 7,
    DestinationAlpha = 8,
    OneMinusDestinationAlpha = 9,
    SourceAlphaSaturated = 10,
    BlendColor = 11,
    OneMinusBlendColor = 12,
    BlendAlpha = 13,
    OneMinusBlendAlpha = 14,
    Source1Color = 15,
    OneMinusSource1Color = 16,
    Source1Alpha = 17,
    OneMinusSource1Alpha = 18,
}

/// MTLBlendOperation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum BlendOp {
    Add = 0,
    Subtract = 1,
    ReverseSubtract = 2,
    Min = 3,
    Max = 4,
}

/// Blending of one color attachment: `rgb = src_rgb * src op dst_rgb * dst`, same for
/// alpha with the `*_alpha` fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Blend {
    pub src: BlendFactor,
    pub dst: BlendFactor,
    pub op: BlendOp,
    pub src_alpha: BlendFactor,
    pub dst_alpha: BlendFactor,
    pub op_alpha: BlendOp,
}

/// MTLColorWriteMask bits.
pub mod write_mask {
    pub const RED: u8 = 8;
    pub const GREEN: u8 = 4;
    pub const BLUE: u8 = 2;
    pub const ALPHA: u8 = 1;
    pub const ALL: u8 = 15;
}

/// Blend and write mask of one color attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentBlend {
    /// None = blending off (the shader output is written as is).
    pub blend: Option<Blend>,
    /// [`write_mask`] bits.
    pub write_mask: u8,
}

impl Default for AttachmentBlend {
    fn default() -> Self {
        AttachmentBlend {
            blend: None,
            write_mask: write_mask::ALL,
        }
    }
}

/// Maximum vertex buffer slot + 1 (buffer(16..) holds constant buffers).
pub const MAX_VERTEX_BUFFERS: u32 = 16;
/// `VertexLayout::stride` value: the stride comes with each draw's buffer binding
/// ([`crate::RenderEncoder::set_vertex_buffer_with_stride`]; macOS 14+, see
/// [`Device::supports_dynamic_strides`]).
pub const DYNAMIC_STRIDE: u32 = u32::MAX;
/// Metal's color attachment limit (D3D11 also has 8 render targets).
pub const MAX_COLOR_ATTACHMENTS: usize = 8;

pub struct PipelineDesc<'a> {
    pub vertex: &'a Function,
    /// None for depth-only / rasterisation-discarding pipelines.
    pub fragment: Option<&'a Function>,
    /// Pixel format of color attachment i (None = unused slot).
    pub colors: &'a [Option<PixelFormat>],
    /// Depth attachment format (also the stencil format if it has stencil).
    pub depth: Option<PixelFormat>,
    /// Blend of color attachment i (missing entries: no blending, all channels written).
    pub blend: &'a [AttachmentBlend],
    pub alpha_to_coverage: bool,
    /// Rasterization samples: the sample count of every attachment (1 = single-sampled;
    /// 2, 4 or 8 where [`Device::supports_sample_count`]).
    pub samples: u32,
    /// Set for vertex functions writing `[[render_target_array_index]]` (layered
    /// rendering needs the pipeline's input primitive topology class): the primitive the
    /// draws use.
    pub input_primitive: Option<crate::Primitive>,
    pub attributes: &'a [VertexAttribute],
    pub layouts: &'a [VertexLayout],
}

/// Fixed-function tessellation state of a pipeline ([`Device::new_tessellation_pipeline`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tessellation {
    /// MTLTessellationPartitionMode: 0 pow2, 1 integer, 2 fractional odd, 3 fractional even.
    pub partition: u32,
    /// 16..=64, even (Metal rounds pow2 / fractional even down to its own rules).
    pub max_factor: u32,
    /// Output triangles wound clockwise (else counter-clockwise).
    pub clockwise: bool,
}

/// A mesh render pipeline (object + mesh + fragment functions): geometry shader draws, and
/// D3D12 mesh pipelines (without an amplification shader: no object function, the draw's
/// grid is the mesh grid).
pub struct MeshPipelineDesc<'a> {
    pub object: Option<&'a Function>,
    pub mesh: &'a Function,
    pub fragment: Option<&'a Function>,
    pub colors: &'a [Option<PixelFormat>],
    pub depth: Option<PixelFormat>,
    pub blend: &'a [AttachmentBlend],
    pub alpha_to_coverage: bool,
    pub samples: u32,
    /// Bytes of the object function's payload (ignored without an object function).
    pub payload_bytes: u32,
    /// Ignored without an object function.
    pub object_threads: u32,
    pub mesh_threads: u32,
    /// False: nothing is rasterized (the mesh function only writes buffers; no fragment
    /// function needed).
    pub rasterize: bool,
}

/// A compiled render pipeline state (immutable, thread-safe, reusable across draws), with
/// the attachments its draws can write ([`crate::writes`] bits; see
/// [`crate::RenderEncoder::writes`]).
pub struct RenderPipeline(
    pub(crate) Id,
    pub(crate) u16,
    /// [`crate::untracked::stores`] bits (G1; all until the creator says otherwise).
    pub(crate) std::sync::atomic::AtomicU8,
);
owned!(RenderPipeline);

impl RenderPipeline {
    /// G1: the stages whose shaders store to device memory (UAV writes, stream output), as
    /// [`crate::untracked::stores`] bits. Render binds of the other stages are reads for the
    /// dependency engine. A pipeline nobody describes counts as storing from every stage.
    pub fn set_stage_stores(&self, mask: u8) {
        self.2.store(mask, std::sync::atomic::Ordering::Relaxed);
    }

    /// See [`Self::set_stage_stores`].
    pub fn stage_stores(&self) -> u8 {
        self.2.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The attachments a draw with this pipeline can write: [`crate::writes`] colour bits,
    /// and [`crate::writes::RASTER`] when it rasterizes (its depth/stencil state's writes
    /// then apply).
    pub fn writes(&self) -> u16 {
        self.1
    }
}

/// [`RenderPipeline::writes`] of a pipeline: colour slot i when it has a format, a fragment
/// function and a non-zero write mask (missing blend entries write every channel), and
/// RASTER when it rasterizes.
pub(crate) fn pipeline_writes(
    fragment: bool,
    rasterize: bool,
    colors: &[Option<PixelFormat>],
    blend: &[AttachmentBlend],
) -> u16 {
    if !rasterize {
        return 0;
    }
    let mut w = crate::writes::RASTER;
    if fragment {
        for (i, c) in colors.iter().enumerate().take(MAX_COLOR_ATTACHMENTS) {
            let mask = blend.get(i).map_or(write_mask::ALL, |b| b.write_mask);
            if c.is_some() && mask & write_mask::ALL != 0 {
                w |= 1 << i;
            }
        }
    }
    w
}

impl Device {
    /// Build a render pipeline. Err carries Metal's diagnostics (e.g. a shader input
    /// without a matching vertex attribute) or the descriptor validation failure.
    pub fn new_render_pipeline(&self, d: &PipelineDesc<'_>) -> Result<RenderPipeline, String> {
        crate::retry_interrupted(|| self.render_pipeline(d, None))
    }

    /// A render pipeline whose vertex function is a post-tessellation vertex function
    /// (`[[patch(...)]]`), drawn with `drawPatches` and a per-patch factor buffer of halves.
    pub fn new_tessellation_pipeline(
        &self,
        d: &PipelineDesc<'_>,
        t: &Tessellation,
    ) -> Result<RenderPipeline, String> {
        crate::retry_interrupted(|| self.render_pipeline(d, Some(t)))
    }

    fn render_pipeline(
        &self,
        d: &PipelineDesc<'_>,
        tess: Option<&Tessellation>,
    ) -> Result<RenderPipeline, String> {
        if d.colors.len() > MAX_COLOR_ATTACHMENTS {
            return Err(format!("{} color attachments", d.colors.len()));
        }
        if let Some(f) = d.colors.iter().flatten().find(|f| f.is_depth()) {
            return Err(format!("depth format {f:?} as a color attachment"));
        }
        if let Some(f) = d.depth.filter(|f| !f.is_depth()) {
            return Err(format!("color format {f:?} as the depth attachment"));
        }
        check_vertex_input(d.attributes, d.layouts)?;
        if ![1, 2, 4, 8].contains(&d.samples) {
            return Err(format!("{} samples", d.samples));
        }
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let new_state = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let tc = crate::timing::start();
        // SAFETY: `new` returns a +1 descriptor released below; the property getters return
        // descriptor-owned sub-objects; all setters take live objects or NSUInteger values
        // validated above; the vertex descriptor is autoreleased into `_pool`;
        // newRenderPipelineStateWithDescriptor:error: returns +1 or nil with an
        // autoreleased NSError.
        let state = unsafe {
            let desc = get(class!("MTLRenderPipelineDescriptor"), sel!("new"));
            set_obj(desc, sel!("setVertexFunction:"), d.vertex.raw());
            if let Some(f) = d.fragment {
                set_obj(desc, sel!("setFragmentFunction:"), f.raw());
            }
            color_attachments(get(desc, sel!("colorAttachments")), d.colors, d.blend);
            if d.samples > 1 {
                set(desc, sel!("setRasterSampleCount:"), d.samples as usize);
            }
            if let Some(p) = d.input_primitive {
                // MTLPrimitiveTopologyClass: Point 1, Line 2, Triangle 3
                let class = match p {
                    crate::Primitive::Point => 1,
                    crate::Primitive::Line | crate::Primitive::LineStrip => 2,
                    crate::Primitive::Triangle | crate::Primitive::TriangleStrip => 3,
                };
                set(desc, sel!("setInputPrimitiveTopology:"), class);
            }
            if d.alpha_to_coverage {
                set_bool(desc, sel!("setAlphaToCoverageEnabled:"), true);
            }
            if let Some(t) = tess {
                // MTLTessellationPartitionMode: Pow2 0, Integer 1, FractionalOdd 2,
                // FractionalEven 3; MTLWinding: Clockwise 0, CounterClockwise 1;
                // MTLTessellationFactorFormatHalf 0, MTLTessellationFactorStepFunctionPerPatch 1,
                // MTLTessellationControlPointIndexTypeNone 0
                set(
                    desc,
                    sel!("setTessellationPartitionMode:"),
                    t.partition as usize,
                );
                set(
                    desc,
                    sel!("setMaxTessellationFactor:"),
                    t.max_factor as usize,
                );
                set(
                    desc,
                    sel!("setTessellationOutputWindingOrder:"),
                    usize::from(!t.clockwise),
                );
                set(desc, sel!("setTessellationFactorFormat:"), 0);
                set(desc, sel!("setTessellationFactorStepFunction:"), 1);
                set(desc, sel!("setTessellationControlPointIndexType:"), 0);
                set_bool(desc, sel!("setTessellationFactorScaleEnabled:"), false);
            }
            if let Some(f) = d.depth {
                set(desc, sel!("setDepthAttachmentPixelFormat:"), f as usize);
                if f.has_stencil() {
                    set(desc, sel!("setStencilAttachmentPixelFormat:"), f as usize);
                }
            }
            let vd = vertex_descriptor(d.attributes, d.layouts);
            if !vd.is_null() {
                set_obj(desc, sel!("setVertexDescriptor:"), vd);
            }
            let s = new_state(
                self.raw(),
                sel!("newRenderPipelineStateWithDescriptor:error:"),
                desc,
                &mut err,
            );
            release(desc);
            s
        };
        crate::timing::compiled(tc);
        if state.is_null() {
            let limits = self.tile_limits();
            let cost = limits.pass_color_cost(d.colors, d.samples);
            return Err(limits.enrich_error(description(err), cost));
        }
        Ok(RenderPipeline(
            state,
            pipeline_writes(d.fragment.is_some(), true, d.colors, d.blend),
            std::sync::atomic::AtomicU8::new(crate::untracked::stores::ALL),
        ))
    }
}

impl Device {
    /// Mesh shaders need Metal 3 (Apple7 / M1 GPUs) and macOS 13.
    pub fn supports_mesh_shaders(&self) -> bool {
        let f = msg!(unsafe extern "C" fn(Id, Sel, isize) -> bool);
        // MTLGPUFamilyMetal3 = 5001
        crate::os_major_version() >= 13
            // SAFETY: live device; supportsFamily: takes an NSInteger (macOS 10.15+).
            && unsafe { f(self.raw(), sel!("supportsFamily:"), 5001) }
    }

    /// Build a mesh render pipeline. Err carries Metal's diagnostics. Retried once after a
    /// compiler-service interruption ([`crate::compiler_interrupted`]).
    pub fn new_mesh_pipeline(&self, d: &MeshPipelineDesc<'_>) -> Result<RenderPipeline, String> {
        crate::retry_interrupted(|| self.mesh_pipeline(d))
    }

    fn mesh_pipeline(&self, d: &MeshPipelineDesc<'_>) -> Result<RenderPipeline, String> {
        if d.colors.len() > MAX_COLOR_ATTACHMENTS {
            return Err(format!("{} color attachments", d.colors.len()));
        }
        if let Some(f) = d.colors.iter().flatten().find(|f| f.is_depth()) {
            return Err(format!("depth format {f:?} as a color attachment"));
        }
        if ![1, 2, 4, 8].contains(&d.samples) {
            return Err(format!("{} samples", d.samples));
        }
        if !self.supports_mesh_shaders() {
            return Err("mesh shaders need Metal 3 (Apple7 GPU, macOS 13)".into());
        }
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let new_state = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, *mut Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let tc = crate::timing::start();
        // SAFETY: as new_render_pipeline: a +1 descriptor released below, descriptor-owned
        // sub-objects, validated values; newRenderPipelineStateWithMeshDescriptor:options:
        // reflection:error: returns +1 or nil with an autoreleased NSError (no reflection
        // asked: null pointer).
        let state = unsafe {
            let desc = get(class!("MTLMeshRenderPipelineDescriptor"), sel!("new"));
            if let Some(o) = d.object {
                set_obj(desc, sel!("setObjectFunction:"), o.raw());
                set(
                    desc,
                    sel!("setPayloadMemoryLength:"),
                    d.payload_bytes as usize,
                );
                set(
                    desc,
                    sel!("setMaxTotalThreadsPerObjectThreadgroup:"),
                    d.object_threads as usize,
                );
            }
            set_obj(desc, sel!("setMeshFunction:"), d.mesh.raw());
            if let Some(f) = d.fragment {
                set_obj(desc, sel!("setFragmentFunction:"), f.raw());
            }
            if !d.rasterize {
                set_bool(desc, sel!("setRasterizationEnabled:"), false);
            }
            set(
                desc,
                sel!("setMaxTotalThreadsPerMeshThreadgroup:"),
                d.mesh_threads as usize,
            );
            color_attachments(get(desc, sel!("colorAttachments")), d.colors, d.blend);
            if d.samples > 1 {
                set(desc, sel!("setRasterSampleCount:"), d.samples as usize);
            }
            if d.alpha_to_coverage {
                set_bool(desc, sel!("setAlphaToCoverageEnabled:"), true);
            }
            if let Some(f) = d.depth {
                set(desc, sel!("setDepthAttachmentPixelFormat:"), f as usize);
                if f.has_stencil() {
                    set(desc, sel!("setStencilAttachmentPixelFormat:"), f as usize);
                }
            }
            let s = new_state(
                self.raw(),
                sel!("newRenderPipelineStateWithMeshDescriptor:options:reflection:error:"),
                desc,
                0,
                std::ptr::null_mut(),
                &mut err,
            );
            release(desc);
            s
        };
        crate::timing::compiled(tc);
        if state.is_null() {
            let limits = self.tile_limits();
            let cost = limits.pass_color_cost(d.colors, d.samples);
            return Err(limits.enrich_error(description(err), cost));
        }
        Ok(RenderPipeline(
            state,
            pipeline_writes(d.fragment.is_some(), d.rasterize, d.colors, d.blend),
            std::sync::atomic::AtomicU8::new(crate::untracked::stores::ALL),
        ))
    }
}

/// Vertex attributes and buffer layouts a vertex descriptor can hold (buffer and location limits).
pub(crate) fn check_vertex_input(
    attributes: &[VertexAttribute],
    layouts: &[VertexLayout],
) -> Result<(), String> {
    if let Some(a) = attributes.iter().find(|a| a.buffer >= MAX_VERTEX_BUFFERS) {
        return Err(format!(
            "attribute {} reads buffer {}",
            a.location, a.buffer
        ));
    }
    if let Some(l) = layouts.iter().find(|l| l.buffer >= MAX_VERTEX_BUFFERS) {
        return Err(format!("vertex layout for buffer {}", l.buffer));
    }
    if let Some(a) = attributes.iter().find(|a| a.location >= 31) {
        return Err(format!("attribute location {}", a.location));
    }
    Ok(())
}

/// An autoreleased MTLVertexDescriptor holding `attributes` and `layouts`, or nil when both
/// are empty. The classic and the Metal 4 pipeline descriptors take the same object.
///
/// # Safety
/// The caller holds an autorelease pool and passed the input through [`check_vertex_input`].
pub(crate) unsafe fn vertex_descriptor(
    attributes: &[VertexAttribute],
    layouts: &[VertexLayout],
) -> Id {
    if attributes.is_empty() && layouts.is_empty() {
        return std::ptr::null_mut();
    }
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    // SAFETY: +[MTLVertexDescriptor vertexDescriptor] is autoreleased into the caller's pool;
    // the attribute and layout arrays are descriptor-owned; indexes are below 31 and 16
    // (check_vertex_input).
    unsafe {
        let vd = get(class!("MTLVertexDescriptor"), sel!("vertexDescriptor"));
        let attrs = get(vd, sel!("attributes"));
        for a in attributes {
            let e = at(
                attrs,
                sel!("objectAtIndexedSubscript:"),
                a.location as usize,
            );
            set(e, sel!("setFormat:"), a.format.0);
            set(e, sel!("setOffset:"), a.offset as usize);
            set(e, sel!("setBufferIndex:"), a.buffer as usize);
        }
        let array = get(vd, sel!("layouts"));
        for l in layouts {
            let e = at(array, sel!("objectAtIndexedSubscript:"), l.buffer as usize);
            // MTLBufferLayoutStrideDynamic = NSUIntegerMax
            let stride = match l.stride {
                DYNAMIC_STRIDE => usize::MAX,
                s => s as usize,
            };
            set(e, sel!("setStride:"), stride);
            // MTLVertexStepFunctionPerVertex = 1, PerInstance = 2
            let (func, rate) = match l.instance_step_rate {
                0 => (1, 1),
                n => (2, n as usize),
            };
            set(e, sel!("setStepFunction:"), func);
            set(e, sel!("setStepRate:"), rate);
        }
        vd
    }
}

/// Pixel formats, write masks and blending of a pipeline descriptor's color attachments.
///
/// # Safety
/// `colors` is a live MTLRenderPipelineColorAttachmentDescriptorArray.
unsafe fn color_attachments(
    colors: Id,
    formats: &[Option<PixelFormat>],
    blend: &[AttachmentBlend],
) {
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
    for (i, fmt) in formats.iter().enumerate() {
        let Some(fmt) = fmt else { continue };
        // SAFETY: the caller's array; index < 8 (checked by the callers).
        unsafe {
            let c = at(colors, sel!("objectAtIndexedSubscript:"), i);
            set(c, sel!("setPixelFormat:"), *fmt as usize);
            let b = blend.get(i).copied().unwrap_or_default();
            set(c, sel!("setWriteMask:"), usize::from(b.write_mask & 15));
            if let Some(b) = b.blend {
                set_bool(c, sel!("setBlendingEnabled:"), true);
                set(c, sel!("setSourceRGBBlendFactor:"), b.src as usize);
                set(c, sel!("setDestinationRGBBlendFactor:"), b.dst as usize);
                set(c, sel!("setRgbBlendOperation:"), b.op as usize);
                set(c, sel!("setSourceAlphaBlendFactor:"), b.src_alpha as usize);
                set(
                    c,
                    sel!("setDestinationAlphaBlendFactor:"),
                    b.dst_alpha as usize,
                );
                set(c, sel!("setAlphaBlendOperation:"), b.op_alpha as usize);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct In { float4 pos [[attribute(0)]]; };
vertex float4 vs_main(In in [[stage_in]]) { return in.pos; }
fragment float4 ps_main() { return float4(1, 0, 0, 1); }
";

    #[test]
    fn pipeline_creation_reports_bad_functions_and_mismatched_inputs() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let lib = dev.compile(MSL).unwrap();
        let err = lib.function("vs_mian").err().expect("bad name is an error");
        assert!(err.contains("vs_mian"), "{err}");

        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let colors = [Some(PixelFormat::Bgra8Unorm)];
        let attrs = [VertexAttribute {
            location: 0,
            format: VertexFormat::FLOAT2,
            buffer: 0,
            offset: 0,
        }];
        let layouts = [VertexLayout {
            buffer: 0,
            stride: 8,
            instance_step_rate: 0,
        }];
        let ok = PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &colors,
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &attrs,
            layouts: &layouts,
        };
        dev.new_render_pipeline(&ok).expect("valid pipeline");

        // The shader reads attribute(0) but the descriptor provides none: Metal refuses
        // and the diagnostic comes back as the error string.
        let missing = PipelineDesc {
            attributes: &[],
            layouts: &[],
            ..ok
        };
        let err = dev
            .new_render_pipeline(&missing)
            .err()
            .expect("missing vertex attribute is an error");
        assert!(err.contains("vertex descriptor"), "{err}");
        eprintln!("Metal said: {err}");

        let clash = [VertexLayout {
            buffer: 16,
            ..layouts[0]
        }];
        let err = dev
            .new_render_pipeline(&PipelineDesc {
                layouts: &clash,
                ..ok
            })
            .err()
            .expect("buffer 16 belongs to constant buffers");
        assert!(err.contains("16"), "{err}");
    }

    /// Blend factors, operations, blend colour and write masks give exact colours.
    #[test]
    fn blending_and_write_masks_are_exact() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::depth::tests::{MSL as QUAD, px, quad};
        use crate::{ColorTarget, Load, RenderPass, StorageMode, TextureUsage};
        use BlendFactor::*;
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(QUAD).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let pipe = |b: AttachmentBlend| {
            dev.new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(fmt)],
                depth: None,
                blend: &[b],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap()
        };
        let blend = |src, dst, op, src_alpha, dst_alpha| AttachmentBlend {
            blend: Some(Blend {
                src,
                dst,
                op,
                src_alpha,
                dst_alpha,
                op_alpha: BlendOp::Add,
            }),
            write_mask: write_mask::ALL,
        };
        let pipes = [
            pipe(blend(One, One, BlendOp::Add, One, One)),
            pipe(blend(
                SourceAlpha,
                OneMinusSourceAlpha,
                BlendOp::Add,
                One,
                Zero,
            )),
            pipe(blend(BlendColor, Zero, BlendOp::Add, One, Zero)),
            pipe(AttachmentBlend {
                blend: None,
                write_mask: write_mask::RED | write_mask::ALPHA,
            }),
            pipe(blend(One, One, BlendOp::ReverseSubtract, One, Zero)),
            pipe(blend(One, One, BlendOp::Max, One, Zero)),
        ];
        let target = dev
            .new_texture_2d(fmt, 4, 4, TextureUsage::RENDER_TARGET, StorageMode::Shared)
            .unwrap();
        let run = |draws: &[(usize, [f32; 4])]| {
            let mut cb = queue.command_buffer();
            let e = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
                texture: &target,
                // destination (0.4, 0.2, 0.2, 1) = (102, 51, 51, 255)
                load: Load::Clear([0.4, 0.2, 0.2, 1.0]),
                layers: crate::Layers::SINGLE,
            })]));
            e.set_blend_color([0.4, 0.2, 0.6, 1.0]);
            for (col, &(p, rgba)) in draws.iter().enumerate() {
                e.set_pipeline(&pipes[p]);
                let x0 = -1.0 + 0.5 * col as f32;
                quad(e, 0.5, x0, x0 + 0.5, rgba);
            }
            cb.commit();
            cb.wait().unwrap();
            [0, 1, 2, 3].map(|x| px(&target, x))
        };
        let got = run(&[
            (0, [0.2, 0.4, 0.0, 0.0]),  // dst + src
            (1, [1.0, 0.0, 0.2, 0.25]), // src * a + dst * (1 - a); alpha = src alpha
            (2, [1.0, 1.0, 1.0, 1.0]),  // src * blend colour
            (3, [1.0, 1.0, 1.0, 0.0]),  // write red and alpha only
        ]);
        assert_eq!(got[0], [153, 153, 51, 255], "additive");
        assert_eq!(got[1], [140, 38, 51, 64], "alpha blend");
        assert_eq!(got[2], [102, 51, 153, 255], "blend colour");
        assert_eq!(got[3], [255, 51, 51, 0], "write mask");
        let got = run(&[
            (4, [0.2, 0.0, 0.4, 1.0]), // dst - src
            (5, [0.2, 0.4, 0.0, 1.0]), // max(src, dst)
        ]);
        assert_eq!(got[0], [51, 51, 0, 255], "reverse subtract");
        assert_eq!(got[1], [102, 102, 51, 255], "max");
    }
}
