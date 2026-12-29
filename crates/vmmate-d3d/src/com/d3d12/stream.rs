//! ID3D12Device2::CreatePipelineState: pipeline state streams (docs/designs/d3d12.md 12.16).
//!
//! A stream is a run of subobjects, each a `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE` followed by
//! its description at the description's natural alignment, the whole subobject padded to
//! pointer alignment (d3dx12.h `CD3DX12_PIPELINE_STATE_STREAM_SUBOBJECT` is
//! `alignas(void*)`; the runtime, vkd3d-proton and Wine's vkd3d parse it the same way). The
//! stream folds into the graphics or compute description the existing PSO paths take; a
//! subobject type absent from the stream keeps the D3D12 default (CD3DX12_*_DESC(D3D12_DEFAULT)).
//!
//! Every subobject is bounds-checked against `SizeInBytes` (app-controlled) before it is read;
//! a type given twice, an unknown type or a truncated subobject is E_INVALIDARG, as the
//! runtime answers. Mesh and amplification shaders are refused (mesh shader tier: not
//! supported in CheckFeatureSupport).
//!
//! A shader subobject with null bytecode or a zero length is an absent stage, as in the
//! runtime and vkd3d-proton: d3dx12's CD3DX12_PIPELINE_STATE_STREAM (Godot 4) carries every
//! stage, CS included, and leaves the unused ones null. Every refusal is logged (refused12).

use super::*;

use core::mem::{ManuallyDrop, align_of, size_of};

/// The largest stream accepted (every subobject once is about 1 KiB).
pub(crate) const MAX_STREAM: usize = 64 << 10;

/// A parsed stream: the description for one of the three PSO paths. A graphics stream also
/// carries its DEPTH_STENCIL1/2 DepthBoundsTestEnable, which the graphics description has no
/// field for (the depth bounds test, docs/designs/d3d12-raster.md).
pub(crate) enum StreamPso {
    Graphics(Box<D3D12_GRAPHICS_PIPELINE_STATE_DESC>, Folded),
    Compute(D3D12_COMPUTE_PIPELINE_STATE_DESC),
    /// A mesh pipeline (VMMATE_D3D12_MESH): the graphics description (no vertex, hull,
    /// domain or geometry shader) and the mesh and amplification shaders.
    Mesh(Box<MeshPso>),
}

/// A mesh pipeline's stream: `g` carries the pixel shader and the fixed-function state.
pub(crate) struct MeshPso {
    pub(crate) g: D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    pub(crate) ms: D3D12_SHADER_BYTECODE,
    /// Null: no amplification shader.
    pub(crate) amp: D3D12_SHADER_BYTECODE,
}

/// What folding a stream into a D3D12_GRAPHICS_PIPELINE_STATE_DESC drops (the executor ignores
/// it today), kept so the pipeline library's digest still tells such descriptions apart. Default:
/// nothing dropped (every legacy description).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Folded {
    /// DEPTH_STENCIL1/2 DepthBoundsTestEnable.
    pub depth_bounds: bool,
    /// DEPTH_STENCIL2 back-face stencil read and write masks, when they differ from the front's.
    pub back_stencil_masks: Option<[u8; 2]>,
    /// RASTERIZER1/2 DepthBias, when it is not a whole number.
    pub depth_bias: Option<f32>,
}

/// Whether a shader subobject names a stage: non-null bytecode of non-zero length (the
/// runtime's test; a null or empty one is the stage left out).
fn present(b: &D3D12_SHADER_BYTECODE) -> bool {
    !b.pShaderBytecode.is_null() && b.BytecodeLength > 0
}

/// E_INVALIDARG for a stream the runtime refuses, logged per reason.
fn refuse(reason: &str) -> Error {
    refused12(&format!("pipeline state stream: {reason}"));
    E_INVALIDARG.into()
}

/// Whether a view instancing declaration renders exactly D3D's single view at location 0:
/// none (ViewInstanceCount 0), or one view at viewport / render target array offset 0 without
/// view instance masking (D3D honours SetViewInstanceMask only under the masking flag, so the
/// mask is a no-op for every PSO accepted here). vmmate-dxil translates SV_ViewID as 0
/// (`Coverage::view_id_zero`), which is exact only for these.
fn single_view(v: &D3D12_VIEW_INSTANCING_DESC) -> bool {
    match v.ViewInstanceCount {
        0 => true,
        1 if v.Flags.0 & D3D12_VIEW_INSTANCING_FLAG_ENABLE_VIEW_INSTANCE_MASKING.0 == 0
            && !v.pViewInstanceLocations.is_null() =>
        {
            // SAFETY: the app's array of ViewInstanceCount (1) locations, checked non-null;
            // read_unaligned copies it bitwise.
            let l = unsafe { v.pViewInstanceLocations.read_unaligned() };
            l.ViewportArrayIndex == 0 && l.RenderTargetArrayIndex == 0
        }
        _ => false,
    }
}

/// (size, alignment) of a subobject type's description; None: not a known type.
fn layout(ty: i32) -> Option<(usize, usize)> {
    macro_rules! of {
        ($t:ty) => {
            Some((size_of::<$t>(), align_of::<$t>()))
        };
    }
    match D3D12_PIPELINE_STATE_SUBOBJECT_TYPE(ty) {
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE => of!(*mut c_void),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS => of!(D3D12_SHADER_BYTECODE),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT => of!(D3D12_STREAM_OUTPUT_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND => of!(D3D12_BLEND_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS => of!(u32),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER => of!(D3D12_RASTERIZER_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1 => of!(D3D12_RASTERIZER_DESC1),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2 => of!(D3D12_RASTERIZER_DESC2),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL => of!(D3D12_DEPTH_STENCIL_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1 => of!(D3D12_DEPTH_STENCIL_DESC1),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2 => of!(D3D12_DEPTH_STENCIL_DESC2),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT => of!(D3D12_INPUT_LAYOUT_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS => of!(D3D12_RT_FORMAT_ARRAY),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC => of!(DXGI_SAMPLE_DESC),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO => of!(D3D12_CACHED_PIPELINE_STATE),
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING => of!(D3D12_VIEW_INSTANCING_DESC),
        _ => None,
    }
}

/// CD3DX12_RASTERIZER_DESC(D3D12_DEFAULT).
fn default_raster() -> D3D12_RASTERIZER_DESC {
    D3D12_RASTERIZER_DESC {
        FillMode: D3D12_FILL_MODE_SOLID,
        CullMode: D3D12_CULL_MODE_BACK,
        FrontCounterClockwise: FALSE,
        DepthBias: D3D12_DEFAULT_DEPTH_BIAS,
        DepthBiasClamp: D3D12_DEFAULT_DEPTH_BIAS_CLAMP,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: TRUE,
        MultisampleEnable: FALSE,
        AntialiasedLineEnable: FALSE,
        ForcedSampleCount: 0,
        ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF,
    }
}

/// CD3DX12_DEPTH_STENCIL_DESC(D3D12_DEFAULT).
fn default_depth() -> D3D12_DEPTH_STENCIL_DESC {
    let face = D3D12_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D12_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
        StencilPassOp: D3D12_STENCIL_OP_KEEP,
        StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
    };
    D3D12_DEPTH_STENCIL_DESC {
        DepthEnable: TRUE,
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
        DepthFunc: D3D12_COMPARISON_FUNC_LESS,
        StencilEnable: FALSE,
        StencilReadMask: D3D12_DEFAULT_STENCIL_READ_MASK as u8,
        StencilWriteMask: D3D12_DEFAULT_STENCIL_WRITE_MASK as u8,
        FrontFace: face,
        BackFace: face,
    }
}

/// CD3DX12_BLEND_DESC(D3D12_DEFAULT).
fn default_blend() -> D3D12_BLEND_DESC {
    let rt = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: FALSE,
        LogicOpEnable: FALSE,
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_ZERO,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_ZERO,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    D3D12_BLEND_DESC {
        AlphaToCoverageEnable: FALSE,
        IndependentBlendEnable: FALSE,
        RenderTarget: [rt; 8],
    }
}

fn stencil_face(f: &D3D12_DEPTH_STENCILOP_DESC1) -> D3D12_DEPTH_STENCILOP_DESC {
    D3D12_DEPTH_STENCILOP_DESC {
        StencilFailOp: f.StencilFailOp,
        StencilDepthFailOp: f.StencilDepthFailOp,
        StencilPassOp: f.StencilPassOp,
        StencilFunc: f.StencilFunc,
    }
}

/// The subobjects of a stream as `(type, offset of its description)`, bounds-checked:
/// every description lies inside `bytes`.
fn subobjects(bytes: &[u8]) -> Result<Vec<(i32, usize)>> {
    let ptr = size_of::<*const c_void>();
    let mut out = Vec::new();
    let mut seen = 0u64;
    let mut off = 0usize;
    while off < bytes.len() {
        let head = bytes
            .get(off..off + 4)
            .ok_or_else(|| refuse("truncated subobject type"))?;
        let ty = i32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let Some((size, align)) = layout(ty) else {
            return Err(refuse(&format!("unknown subobject type {ty}")));
        };
        // (a known type is 0..=28: the bit fits)
        let bit = 1u64 << ty;
        if seen & bit != 0 {
            return Err(refuse(&format!("subobject type {ty} given twice")));
        }
        seen |= bit;
        let data = (off + 4).next_multiple_of(align);
        let end = data
            .checked_add(size)
            .filter(|&e| e <= bytes.len())
            .ok_or_else(|| refuse(&format!("subobject type {ty} truncated")))?;
        out.push((ty, data));
        off = end.next_multiple_of(ptr);
    }
    Ok(out)
}

/// Parses the stream `bytes` (`D3D12_PIPELINE_STATE_STREAM_DESC`'s memory). The root
/// signature in the result is borrowed from the stream (no reference taken: the result is
/// dropped as `ManuallyDrop` fields, so none is released either). `mesh`: mesh and
/// amplification shaders are taken (VMMATE_D3D12_MESH), else refused as before.
pub(crate) fn parse(bytes: &[u8], mesh: bool) -> Result<StreamPso> {
    if bytes.len() > MAX_STREAM {
        return Err(refuse("larger than 64 KiB"));
    }
    let mut g = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        BlendState: default_blend(),
        SampleMask: u32::MAX,
        RasterizerState: default_raster(),
        DepthStencilState: default_depth(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    let mut cs = D3D12_SHADER_BYTECODE::default();
    let (mut ms, mut amp) = (None, None);
    let mut root: *mut c_void = std::ptr::null_mut();
    let mut folded = Folded::default();
    for (ty, at) in subobjects(bytes)? {
        let p = bytes[at..].as_ptr();
        macro_rules! rd {
            ($t:ty) => {
                // SAFETY: `subobjects` checked that size_of::<$t>() bytes at `at` lie inside
                // `bytes`; read_unaligned copies them bitwise (the stream need not be aligned).
                unsafe { p.cast::<$t>().read_unaligned() }
            };
        }
        match D3D12_PIPELINE_STATE_SUBOBJECT_TYPE(ty) {
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE => root = rd!(*mut c_void),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS => g.VS = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS => g.PS = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS => g.DS = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS => g.HS = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS => g.GS = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS => cs = rd!(D3D12_SHADER_BYTECODE),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS => {
                let b = rd!(D3D12_SHADER_BYTECODE);
                if !present(&b) {
                    continue;
                }
                if !mesh {
                    return Err(refuse("mesh/amplification shaders are not supported"));
                }
                if ty == D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS.0 {
                    ms = Some(b);
                } else {
                    amp = Some(b);
                }
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT => {
                g.StreamOutput = rd!(D3D12_STREAM_OUTPUT_DESC)
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND => g.BlendState = rd!(D3D12_BLEND_DESC),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK => g.SampleMask = rd!(u32),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER => {
                g.RasterizerState = rd!(D3D12_RASTERIZER_DESC)
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1 => {
                let r = rd!(D3D12_RASTERIZER_DESC1);
                folded.depth_bias = (r.DepthBias.fract() != 0.0).then_some(r.DepthBias);
                g.RasterizerState = D3D12_RASTERIZER_DESC {
                    FillMode: r.FillMode,
                    CullMode: r.CullMode,
                    FrontCounterClockwise: r.FrontCounterClockwise,
                    // the integer bias the executor takes (D3D11 rasterizer state)
                    DepthBias: r.DepthBias as i32,
                    DepthBiasClamp: r.DepthBiasClamp,
                    SlopeScaledDepthBias: r.SlopeScaledDepthBias,
                    DepthClipEnable: r.DepthClipEnable,
                    MultisampleEnable: r.MultisampleEnable,
                    AntialiasedLineEnable: r.AntialiasedLineEnable,
                    ForcedSampleCount: r.ForcedSampleCount,
                    ConservativeRaster: r.ConservativeRaster,
                };
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2 => {
                let r = rd!(D3D12_RASTERIZER_DESC2);
                folded.depth_bias = (r.DepthBias.fract() != 0.0).then_some(r.DepthBias);
                let m = r.LineRasterizationMode;
                g.RasterizerState = D3D12_RASTERIZER_DESC {
                    FillMode: r.FillMode,
                    CullMode: r.CullMode,
                    FrontCounterClockwise: r.FrontCounterClockwise,
                    DepthBias: r.DepthBias as i32,
                    DepthBiasClamp: r.DepthBiasClamp,
                    SlopeScaledDepthBias: r.SlopeScaledDepthBias,
                    DepthClipEnable: r.DepthClipEnable,
                    // the D3D12 mapping of the two legacy flags (d3d12.h
                    // D3D12_LINE_RASTERIZATION_MODE)
                    MultisampleEnable: (m == D3D12_LINE_RASTERIZATION_MODE_QUADRILATERAL_WIDE
                        || m == D3D12_LINE_RASTERIZATION_MODE_QUADRILATERAL_NARROW)
                        .into(),
                    AntialiasedLineEnable: (m == D3D12_LINE_RASTERIZATION_MODE_ALPHA_ANTIALIASED)
                        .into(),
                    ForcedSampleCount: r.ForcedSampleCount,
                    ConservativeRaster: r.ConservativeRaster,
                };
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL => {
                g.DepthStencilState = rd!(D3D12_DEPTH_STENCIL_DESC)
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1 => {
                let d = rd!(D3D12_DEPTH_STENCIL_DESC1);
                folded.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                g.DepthStencilState = D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: d.DepthEnable,
                    DepthWriteMask: d.DepthWriteMask,
                    DepthFunc: d.DepthFunc,
                    StencilEnable: d.StencilEnable,
                    StencilReadMask: d.StencilReadMask,
                    StencilWriteMask: d.StencilWriteMask,
                    FrontFace: d.FrontFace,
                    BackFace: d.BackFace,
                };
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2 => {
                let d = rd!(D3D12_DEPTH_STENCIL_DESC2);
                folded.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                let back = [d.BackFace.StencilReadMask, d.BackFace.StencilWriteMask];
                folded.back_stencil_masks = (back
                    != [d.FrontFace.StencilReadMask, d.FrontFace.StencilWriteMask])
                .then_some(back);
                if folded.back_stencil_masks.is_some() {
                    once12("pipeline state stream: per-face stencil masks: the front face's apply");
                }
                g.DepthStencilState = D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: d.DepthEnable,
                    DepthWriteMask: d.DepthWriteMask,
                    DepthFunc: d.DepthFunc,
                    StencilEnable: d.StencilEnable,
                    StencilReadMask: d.FrontFace.StencilReadMask,
                    StencilWriteMask: d.FrontFace.StencilWriteMask,
                    FrontFace: stencil_face(&d.FrontFace),
                    BackFace: stencil_face(&d.BackFace),
                };
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT => {
                g.InputLayout = rd!(D3D12_INPUT_LAYOUT_DESC)
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE => {
                g.IBStripCutValue = D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(rd!(i32))
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY => {
                g.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE(rd!(i32))
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS => {
                let f = rd!(D3D12_RT_FORMAT_ARRAY);
                if f.NumRenderTargets > 8 {
                    return Err(refuse("more than 8 render targets"));
                }
                g.RTVFormats = f.RTFormats;
                g.NumRenderTargets = f.NumRenderTargets;
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT => {
                g.DSVFormat = DXGI_FORMAT(rd!(i32))
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC => g.SampleDesc = rd!(DXGI_SAMPLE_DESC),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK => g.NodeMask = rd!(u32),
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO => {
                g.CachedPSO = rd!(D3D12_CACHED_PIPELINE_STATE)
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS => {
                g.Flags = D3D12_PIPELINE_STATE_FLAGS(rd!(i32))
            }
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING => {
                if !single_view(&rd!(D3D12_VIEW_INSTANCING_DESC)) {
                    return Err(refuse("view instancing is not supported"));
                }
            }
            // (`subobjects` returned only the types `layout` knows)
            _ => return Err(refuse(&format!("subobject type {ty} unhandled"))),
        }
    }
    // SAFETY: an interface pointer from the app's stream (or null): Option<I> has the
    // pointer's representation; ManuallyDrop keeps the borrow from releasing it.
    let sig = ManuallyDrop::new(unsafe {
        std::mem::transmute::<*mut c_void, Option<ID3D12RootSignature>>(root)
    });
    if let Some(ms) = ms {
        let other = [&g.VS, &g.DS, &g.HS, &g.GS].into_iter().any(present);
        if other || present(&cs) || g.StreamOutput.NumEntries != 0 {
            return Err(refuse(
                "a mesh shader together with vertex, tessellation, geometry or compute shaders or stream output",
            ));
        }
        g.pRootSignature = sig;
        return Ok(StreamPso::Mesh(Box::new(MeshPso {
            g,
            ms,
            amp: amp.unwrap_or_default(),
        })));
    }
    if amp.is_some() {
        return Err(refuse("an amplification shader without a mesh shader"));
    }
    if !present(&cs) {
        g.pRootSignature = sig;
        return Ok(StreamPso::Graphics(Box::new(g), folded));
    }
    // beside a compute shader only a vertex shader is refused; other graphics stages are ignored
    // and the stream is compute (vkd3d-proton)
    if present(&g.VS) {
        return Err(refuse("a compute shader together with a vertex shader"));
    }
    Ok(StreamPso::Compute(D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: sig,
        CS: cs,
        NodeMask: g.NodeMask,
        CachedPSO: g.CachedPSO,
        Flags: g.Flags,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stream as parsed with mesh shaders off (the default).
    fn parse(bytes: &[u8]) -> Result<StreamPso> {
        super::parse(bytes, false)
    }

    /// A d3dx12-style stream: each subobject `alignas(void*)`, its description at its own
    /// alignment after the type.
    fn push<T>(s: &mut Vec<u8>, ty: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, v: &T) {
        let start = s.len();
        s.extend_from_slice(&ty.0.to_le_bytes());
        let data = (start + 4).next_multiple_of(align_of::<T>());
        s.resize(data, 0);
        // SAFETY: plain-data descriptions viewed as bytes.
        let b = unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) };
        s.extend_from_slice(b);
        let end = s.len().next_multiple_of(size_of::<*const c_void>());
        s.resize(end, 0);
    }

    /// vmmate-dxil translates SV_ViewID as 0 (`Coverage::view_id_zero`; its test
    /// tests/coverage.rs view_id_is_zero_without_view_instancing): a PSO is created only when
    /// that is D3D's value, one view at location 0 and no masking.
    #[test]
    fn view_instancing_is_accepted_only_where_sv_view_id_is_zero() {
        let at = |vp: u32, rt: u32| D3D12_VIEW_INSTANCE_LOCATION {
            ViewportArrayIndex: vp,
            RenderTargetArrayIndex: rt,
        };
        let desc = |n: u32, l: &[D3D12_VIEW_INSTANCE_LOCATION], f| D3D12_VIEW_INSTANCING_DESC {
            ViewInstanceCount: n,
            pViewInstanceLocations: if l.is_empty() {
                std::ptr::null()
            } else {
                l.as_ptr()
            },
            Flags: f,
        };
        let none = D3D12_VIEW_INSTANCING_FLAG_NONE;
        let mask = D3D12_VIEW_INSTANCING_FLAG_ENABLE_VIEW_INSTANCE_MASKING;
        let (zero, rt1, vp2) = ([at(0, 0)], [at(0, 1)], [at(2, 0)]);
        assert!(single_view(&desc(0, &[], none)));
        assert!(single_view(&desc(0, &[], mask)));
        assert!(single_view(&desc(1, &zero, none)));
        assert!(!single_view(&desc(1, &rt1, none)));
        assert!(!single_view(&desc(1, &vp2, none)));
        assert!(!single_view(&desc(1, &zero, mask)));
        assert!(!single_view(&desc(1, &[], none)));
        assert!(!single_view(&desc(2, &[at(0, 0), at(0, 0)], none)));
    }

    #[test]
    fn graphics_stream_folds_into_a_description_with_defaults() {
        let code = [1u8, 2, 3, 4];
        let vs = D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: 4,
        };
        let mut s = Vec::new();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &0x1234usize,
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, &vs);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
            &3u32,
        );
        let mut rt = D3D12_RT_FORMAT_ARRAY {
            NumRenderTargets: 1,
            ..Default::default()
        };
        rt.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
            &rt,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
            &DXGI_FORMAT_D32_FLOAT.0,
        );
        let Ok(StreamPso::Graphics(g, _)) = parse(&s) else {
            panic!("graphics stream");
        };
        // the borrowed pointer is only compared, never called (ManuallyDrop: no Release)
        assert_eq!(
            g.pRootSignature.as_ref().map(|r| r.as_raw() as usize),
            Some(0x1234)
        );
        assert_eq!(g.VS.pShaderBytecode, vs.pShaderBytecode);
        assert_eq!(
            g.PrimitiveTopologyType,
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
        );
        assert_eq!(g.NumRenderTargets, 1);
        assert_eq!(g.RTVFormats[0], DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(g.DSVFormat, DXGI_FORMAT_D32_FLOAT);
        // absent subobjects keep the D3D12 defaults
        assert_eq!(g.SampleMask, u32::MAX);
        assert_eq!(g.SampleDesc.Count, 1);
        assert_eq!(g.RasterizerState.CullMode, D3D12_CULL_MODE_BACK);
        assert!(g.RasterizerState.DepthClipEnable.as_bool());
        assert!(g.DepthStencilState.DepthEnable.as_bool());
        assert_eq!(g.BlendState.RenderTarget[0].RenderTargetWriteMask, 0xF);
    }

    /// d3dx12's CD3DX12_PIPELINE_STATE_STREAM as Godot 4 fills it: every subobject in its
    /// declaration order, defaults for the ones left alone, a null root signature, an empty
    /// input layout, and every stage present with the unused ones null.
    fn d3dx12_stream(
        vs: D3D12_SHADER_BYTECODE,
        ps: D3D12_SHADER_BYTECODE,
        cs: D3D12_SHADER_BYTECODE,
    ) -> Vec<u8> {
        use D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1 as DS1;
        let null = D3D12_SHADER_BYTECODE::default();
        let d = default_depth();
        let depth1 = D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: d.DepthEnable,
            DepthWriteMask: d.DepthWriteMask,
            DepthFunc: d.DepthFunc,
            StencilEnable: d.StencilEnable,
            StencilReadMask: d.StencilReadMask,
            StencilWriteMask: d.StencilWriteMask,
            FrontFace: d.FrontFace,
            BackFace: d.BackFace,
            DepthBoundsTestEnable: FALSE,
        };
        let mut rt = D3D12_RT_FORMAT_ARRAY {
            NumRenderTargets: 1,
            ..Default::default()
        };
        rt.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut s = Vec::new();
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, &0u32);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK, &0u32);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &0usize,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT,
            &D3D12_INPUT_LAYOUT_DESC::default(),
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE,
            &0u32,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
            &3u32,
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, &vs);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, &null);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT,
            &D3D12_STREAM_OUTPUT_DESC::default(),
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS, &null);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS, &null);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, &ps);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS, &cs);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND,
            &default_blend(),
        );
        push(&mut s, DS1, &depth1);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
            &DXGI_FORMAT_UNKNOWN.0,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
            &default_raster(),
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
            &rt,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
            &DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK,
            &u32::MAX,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO,
            &D3D12_CACHED_PIPELINE_STATE::default(),
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING,
            &D3D12_VIEW_INSTANCING_DESC::default(),
        );
        s
    }

    #[test]
    fn d3dx12_full_stream_null_stages_are_absent() {
        let code = [1u8, 2, 3, 4];
        let some = D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: 4,
        };
        let null = D3D12_SHADER_BYTECODE::default();
        // non-null bytecode of length zero is an absent stage too
        let empty = D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: 0,
        };
        // graphics: VS and PS, CS null (Godot's render_pipeline_create)
        for cs in [null, empty] {
            let Ok(StreamPso::Graphics(g, _)) = parse(&d3dx12_stream(some, some, cs)) else {
                panic!("graphics stream with an absent CS");
            };
            assert_eq!(g.VS.pShaderBytecode, some.pShaderBytecode);
            assert_eq!(g.PS.pShaderBytecode, some.pShaderBytecode);
            assert!(g.pRootSignature.is_none());
            assert_eq!(g.InputLayout.NumElements, 0);
            assert_eq!(g.NumRenderTargets, 1);
            assert_eq!(
                g.PrimitiveTopologyType,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
            );
        }
        // compute: CS, VS and PS null or empty
        for gfx in [null, empty] {
            let Ok(StreamPso::Compute(c)) = parse(&d3dx12_stream(gfx, gfx, some)) else {
                panic!("compute stream with absent graphics stages");
            };
            assert_eq!(c.CS.pShaderBytecode, some.pShaderBytecode);
            assert_eq!(c.CS.BytecodeLength, 4);
            assert!(c.pRootSignature.is_none());
        }
        // a CS beside a VS is refused; beside a PS alone the stream is compute (vkd3d-proton)
        assert!(parse(&d3dx12_stream(some, some, some)).is_err());
        assert!(parse(&d3dx12_stream(some, null, some)).is_err());
        assert!(matches!(
            parse(&d3dx12_stream(null, some, some)),
            Ok(StreamPso::Compute(_))
        ));
        // a null or empty mesh/amplification subobject (CD3DX12_PIPELINE_STATE_STREAM2) is absent
        for ty in [
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
        ] {
            for b in [null, empty] {
                let mut s = d3dx12_stream(some, some, null);
                push(&mut s, ty, &b);
                assert!(matches!(parse(&s), Ok(StreamPso::Graphics(..))));
            }
        }
    }

    #[test]
    fn compute_stream_and_bad_streams() {
        let code = [0u8; 4];
        let cs = D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: 4,
        };
        let mut s = Vec::new();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &0usize,
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS, &cs);
        assert!(matches!(parse(&s), Ok(StreamPso::Compute(_))));
        // truncated: the last subobject's description cut short (half of it: 8 bytes on 64-bit,
        // 4 on 32-bit, where the whole CS subobject is 12 bytes)
        assert!(parse(&s[..s.len() - size_of::<D3D12_SHADER_BYTECODE>() / 2]).is_err());
        // a type twice
        let mut d = s.clone();
        push(&mut d, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS, &cs);
        assert!(parse(&d).is_err());
        // an unknown type, a negative one
        for ty in [99, -1] {
            let mut u = s.clone();
            push(&mut u, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE(ty), &0u32);
            assert!(parse(&u).is_err(), "{ty}");
        }
        // compute and vertex shaders together (a pixel shader alone beside it: compute)
        let mut m = s.clone();
        push(&mut m, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, &cs);
        assert!(parse(&m).is_err());
        // mesh shaders are refused; a header with no room is refused
        let mut ms = Vec::new();
        push(&mut ms, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, &cs);
        assert!(parse(&ms).is_err());
        assert!(parse(&[0u8, 0]).is_err());
        assert!(parse(&vec![0u8; MAX_STREAM + 8]).is_err());
        // too many render targets
        let mut rt = Vec::new();
        let f = D3D12_RT_FORMAT_ARRAY {
            NumRenderTargets: 9,
            ..Default::default()
        };
        push(
            &mut rt,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
            &f,
        );
        assert!(parse(&rt).is_err());
    }

    /// DEPTH_STENCIL1 and DEPTH_STENCIL2 carry DepthBoundsTestEnable beside the depth state
    /// (d3d12-raster.md); DEPTH_STENCIL and a stream without one have it off.
    #[test]
    fn depth_bounds_enable_comes_out_of_the_stream() {
        let enable = |s: &[u8]| match parse(s) {
            Ok(StreamPso::Graphics(g, f)) => {
                (f.depth_bounds, g.DepthStencilState.DepthEnable.as_bool())
            }
            _ => panic!("graphics stream"),
        };
        let base = || {
            let mut s = Vec::new();
            push(
                &mut s,
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                &3u32,
            );
            s
        };
        assert_eq!(enable(&base()), (false, true));
        let d1 = D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: TRUE,
            DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
            DepthFunc: D3D12_COMPARISON_FUNC_LESS,
            DepthBoundsTestEnable: TRUE,
            ..Default::default()
        };
        let mut s = base();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1,
            &d1,
        );
        assert_eq!(enable(&s), (true, true));
        let mut s = base();
        let off = D3D12_DEPTH_STENCIL_DESC1 {
            DepthBoundsTestEnable: FALSE,
            ..d1
        };
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1,
            &off,
        );
        assert_eq!(enable(&s), (false, true));
        let d2 = D3D12_DEPTH_STENCIL_DESC2 {
            DepthEnable: FALSE,
            DepthBoundsTestEnable: TRUE,
            ..Default::default()
        };
        let mut s = base();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2,
            &d2,
        );
        assert_eq!(
            enable(&s),
            (true, false),
            "the test reads stored depth: no depth test needed"
        );
    }

    /// With VMMATE_D3D12_MESH on, a stream with a mesh shader (and an amplification shader)
    /// is a mesh pipeline; a vertex, hull, domain, geometry or compute shader beside it, or
    /// an amplification shader alone, is E_INVALIDARG. Off: refused as before.
    #[test]
    fn mesh_streams_parse_only_with_the_switch() {
        let code = [7u8; 4];
        let b = D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: 4,
        };
        let mut s = Vec::new();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &0usize,
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, &b);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, &b);
        assert!(parse(&s).is_err());
        let Ok(StreamPso::Mesh(m)) = super::parse(&s, true) else {
            panic!("mesh stream");
        };
        assert_eq!(m.ms.pShaderBytecode, b.pShaderBytecode);
        assert!(m.amp.pShaderBytecode.is_null());
        assert_eq!(m.g.PS.pShaderBytecode, b.pShaderBytecode);
        let mut a = s.clone();
        push(&mut a, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, &b);
        let Ok(StreamPso::Mesh(m)) = super::parse(&a, true) else {
            panic!("mesh stream with an amplification shader");
        };
        assert_eq!(m.amp.pShaderBytecode, b.pShaderBytecode);
        // a null mesh shader subobject is no mesh shader (a plain graphics stream)
        let mut n = Vec::new();
        push(
            &mut n,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
            &D3D12_SHADER_BYTECODE::default(),
        );
        assert!(matches!(parse(&n), Ok(StreamPso::Graphics(..))));
        for ty in [
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS,
        ] {
            let mut x = s.clone();
            push(&mut x, ty, &b);
            assert!(super::parse(&x, true).is_err(), "{}", ty.0);
        }
        let mut alone = Vec::new();
        push(&mut alone, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, &b);
        push(&mut alone, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, &b);
        assert!(super::parse(&alone, true).is_err());
    }
}
