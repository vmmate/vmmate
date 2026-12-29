//! The contract between the shaders this crate produces (translated SM1-3 bytecode in
//! [`crate::sm`], generated fixed-function shaders in [`crate::ff`]) and the device that
//! binds their resources (vmmate-d3d's `d3d9` module). Both sides use only these
//! constants, so the layout is defined once.
//!
//! Every shader is a DXBC SM5.0 container (`ISGN`/`OSGN`/`SHEX`) that VMMate's executor
//! translates to MSL like any Direct3D 11 shader; D3D9 differences are resolved here, at
//! translation time, not in the executor.
//!
//! ## Constant buffers (per stage, D3D11 slots)
//! | slot | content |
//! |---|---|
//! | [`CB_FLOAT`] 0 | `c#`: float4 registers (VS 256, PS 224), as set by Set*ShaderConstantF |
//! | [`CB_INTBOOL`] 1 | `i#` at `[0..16)` (int4), `b#` at `[16..32)` (`.x` = 0 or 1, uint) |
//! | [`CB_VMM`] 2 | VMMate internals: [`vs_vmm`] / [`ps_vmm`] |
//! | [`CB_FF`] 3 | fixed-function constants (generated shaders only): [`ff_vs`] |
//!
//! `def`/`defi`/`defb` constants of a shader are immediates in its DXBC (they override
//! the app's values for that register, as in D3D9) unless the register is read with a
//! relative index, in which case the translator reports it in [`ShaderInfo::defs`] and the
//! device writes the value into its copy of the constant buffer.
//!
//! ## Textures and samplers
//! Pixel sampler `s#` (0..16) is texture `t#` + sampler `s#` of the pixel stage; vertex
//! sampler `s#` (D3DVERTEXTEXTURESAMPLER0..3 = device sampler 257..260) is `t#`/`s#` of
//! the vertex stage. The texture's dimension comes from `dcl_2d/cube/volume` (SM2+), or
//! from [`PsVariant::sampler_dims`] when the shader has no declaration (ps_1_x).
//!
//! ## Linkage (vertex outputs -> pixel inputs), by semantic name
//! - position: `SV_Position` (system value 1); `vPos` in a pixel shader reads it too.
//! - D3D9 usage `n` with index `i` is semantic [`usage_name`]`(n)` index `i` for vertex
//!   inputs, vertex outputs (vs_3_0 `dcl_*` outputs) and pixel inputs (ps_3_0 `dcl_*`).
//! - vs_1_1..vs_2_x outputs: `oD0/oD1` = `COLOR0/1` (saturated, as D3D9 clamps them),
//!   `oT0..7` = `TEXCOORD0..7`, `oFog` = `FOG0` (`.x`), `oPts` = `PSIZE0` (`.x`). Such a
//!   vertex shader (and the fixed-function vertex shader) always declares the whole
//!   [`LEGACY_OUTPUTS`] set, writing 0 to registers it does not write (1 to oD0), so any
//!   pixel shader up to ps_2_x (and the fixed-function pixel shader) links with it.
//! - ps_1_x..ps_2_x inputs: `v0/v1` = `COLOR0/1`, `t0..7` = `TEXCOORD0..7`.
//! - A vs_3_0 / ps_3_0 pair links by name; when the pixel shader reads a semantic the
//!   vertex shader does not write, the device translates the vertex shader again with
//!   [`VsVariant::extra_outputs`] (written as 0).
//! - Interpolants are full float4 (mask xyzw) in both signatures. Vertex inputs are float4
//!   (mask xyzw, component type float): Metal fills missing components with (0, 0, 0, 1)
//!   like D3D9.
//!
//! ## Rasterization conventions
//! D3D9 samples pixel centres at integer coordinates, Metal (and D3D10+) at +0.5. Every
//! vertex shader ends with `pos.xy += vs_vmm::POS_FIXUP.xy * pos.w`; the device stores
//! `(1 / viewport width, -1 / viewport height)` there (half a pixel right and down).
//! Depth: D3D9's clip-space z range [0, w] is Metal's: nothing to do.

/// Constant buffer slots (both stages).
pub const CB_FLOAT: u32 = 0;
pub const CB_INTBOOL: u32 = 1;
pub const CB_VMM: u32 = 2;
pub const CB_FF: u32 = 3;

/// Float constant registers per stage.
pub const VS_FLOAT_CONSTANTS: u32 = 256;
pub const PS_FLOAT_CONSTANTS: u32 = 224;
/// `i#` registers (int4, at CB_INTBOOL[0..16)) and `b#` registers (CB_INTBOOL[16..32).x).
pub const INT_CONSTANTS: u32 = 16;
pub const BOOL_CONSTANTS: u32 = 16;
pub const BOOL_BASE: u32 = 16;
/// Size of the CB_INTBOOL buffer in float4 registers.
pub const INTBOOL_REGISTERS: u32 = BOOL_BASE + BOOL_CONSTANTS;

/// Vertex-stage VMMate internals (CB_VMM), in float4 registers.
pub mod vs_vmm {
    /// `.xy`: added to the output position's xy, times its w (half-pixel offset).
    pub const POS_FIXUP: u32 = 0;
    /// User clip planes 0..5 in clip space (D3DRS_CLIPPLANEENABLE, SetClipPlane; the
    /// device converts the fixed function's world-space planes; disabled ones are
    /// (0, 0, 0, 1), never clipping).
    pub const CLIP_PLANES: u32 = 1;
    /// Point size: `.x` D3DRS_POINTSIZE (a shader that writes no point size draws its
    /// points this big), `.y` POINTSIZE_MIN, `.z` min(POINTSIZE_MAX, the device's maximum)
    /// (D3DRS_POINTSIZE and a vs_1/2 oPts are clamped to them; a vs_3_0 PSIZE output is
    /// passed as written).
    pub const POINT_SIZE: u32 = 7;
    /// Registers in the buffer.
    pub const SIZE: u32 = 8;
}

/// The output register of PSIZE in vs_3_0 shaders that declare none (below the clip
/// distance outputs, above the extra outputs a shader may need).
pub const VS3_PSIZE_OUTPUT: u32 = CLIP_OUTPUT - 1;

/// Output registers of SV_ClipDistance0 (planes 0..3) and SV_ClipDistance1 (4, 5).
pub const CLIP_OUTPUT: u32 = 30;

/// The SV_ClipDistance output declarations for `n` planes: (register, index, mask).
pub fn clip_outputs(n: u8) -> Vec<(u32, u32, u8)> {
    let n = n.min(6);
    (0..n.div_ceil(4))
        .map(|k| {
            let lanes = (n - k * 4).min(4);
            (CLIP_OUTPUT + u32::from(k), u32::from(k), (1u8 << lanes) - 1)
        })
        .collect()
}

/// Pixel-stage VMMate internals (CB_VMM), in float4 registers.
pub mod ps_vmm {
    /// `.x`: the alpha test reference (D3DRS_ALPHAREF / 255).
    pub const ALPHA_REF: u32 = 0;
    /// rgba: D3DRS_FOGCOLOR.
    pub const FOG_COLOR: u32 = 1;
    /// `.x` start, `.y` end, `.z` density, `.w` 1 / (end - start) (0 when end == start).
    pub const FOG_PARAMS: u32 = 2;
    /// rgba: D3DRS_TEXTUREFACTOR (fixed-function pixel shader).
    pub const TEXTURE_FACTOR: u32 = 3;
    /// rgba per stage 0..8: D3DTSS_CONSTANT (fixed-function pixel shader).
    pub const STAGE_CONSTANT: u32 = 4;
    /// Per stage 0..8: `.xyzw` = D3DTSS_BUMPENVMAT00, 01, 10, 11.
    pub const BUMP_MATRIX: u32 = 12;
    /// Per stage 0..8: `.x` = D3DTSS_BUMPENVLSCALE, `.y` = D3DTSS_BUMPENVLOFFSET.
    pub const BUMP_LUMINANCE: u32 = 20;
    /// Registers in the buffer.
    pub const SIZE: u32 = 28;
}

/// Fixed-function vertex constants (CB_FF of the generated vertex shader), in float4
/// registers. Matrices are stored as 4 columns of the D3D (row-vector) matrix, so
/// `out.x = dp4(v, M[0])`, ...
pub mod ff_vs {
    /// World * View * Projection.
    pub const WORLD_VIEW_PROJ: u32 = 0;
    /// World * View (eye space for lighting, fog and texture coordinate generation).
    pub const WORLD_VIEW: u32 = 4;
    /// Inverse transpose of World * View (normals), 3 columns used (xyz).
    pub const NORMAL_MATRIX: u32 = 8;
    /// D3DFVF_XYZRHW / POSITIONT: `.xy` scale and `.zw` offset from pixel coordinates to
    /// NDC: `ndc.xy = p.xy * VIEWPORT.xy + VIEWPORT.zw` (before the half-pixel fixup).
    pub const VIEWPORT: u32 = 12;
    /// Material: diffuse, ambient, specular, emissive (rgba), power (`.x`).
    pub const MATERIAL_DIFFUSE: u32 = 13;
    pub const MATERIAL_AMBIENT: u32 = 14;
    pub const MATERIAL_SPECULAR: u32 = 15;
    pub const MATERIAL_EMISSIVE: u32 = 16;
    pub const MATERIAL_POWER: u32 = 17;
    /// D3DRS_AMBIENT (rgba).
    pub const GLOBAL_AMBIENT: u32 = 18;
    /// `.x` fog start, `.y` fog end, `.z` density, `.w` 1 / (end - start) (vertex fog).
    pub const FOG_PARAMS: u32 = 19;
    /// Lights 0..8, [`LIGHT_REGISTERS`] registers each, from `LIGHTS`:
    /// +0 diffuse, +1 specular, +2 ambient (rgba), +3 position (eye space, xyz),
    /// +4 direction (eye space, xyz, normalized, pointing *from* the light),
    /// +5 (range, attenuation0, attenuation1, attenuation2),
    /// +6 (falloff, cos(theta / 2), cos(phi / 2), 0).
    pub const LIGHTS: u32 = 20;
    pub const LIGHT_REGISTERS: u32 = 7;
    /// Texture transforms of stages 0..8 (D3DTS_TEXTURE0..7), 4 columns each.
    pub const TEXTURE_MATRICES: u32 = LIGHTS + 8 * LIGHT_REGISTERS;
    /// Point size (point lists): `.x` D3DRS_POINTSIZE, `.y` POINTSIZE_MIN, `.z`
    /// POINTSIZE_MAX, `.w` the viewport height (scaling).
    pub const POINT_SIZE: u32 = TEXTURE_MATRICES + 8 * 4;
    /// D3DRS_POINTSCALE_A, _B, _C, and `.w` 1 when D3DRS_POINTSCALEENABLE.
    pub const POINT_SCALE: u32 = POINT_SIZE + 1;
    /// Registers in the buffer.
    pub const SIZE: u32 = POINT_SCALE + 1;
    /// Vertex blending (D3DRS_VERTEXBLEND with VMMATE_D3D9_CAPS): registers past `SIZE` that
    /// only the blending shaders declare ([`SIZE_BLEND`]), filled only when the state blends.
    /// D3DTS_PROJECTION, 4 columns.
    pub const PROJECTION: u32 = SIZE;
    /// WORLDMATRIX(i) * VIEW for i = 1..=3, 4 columns each (matrix 0 is `WORLD_VIEW`).
    pub const BLEND_WORLD_VIEW: u32 = PROJECTION + 4;
    /// Their normal matrices (inverse transpose, 3 columns each; matrix 0's is
    /// `NORMAL_MATRIX`).
    pub const BLEND_NORMAL: u32 = BLEND_WORLD_VIEW + 3 * 4;
    /// Registers in the buffer of a blending shader.
    pub const SIZE_BLEND: u32 = BLEND_NORMAL + 3 * 3;
    /// Tweening (docs/specs/d3d9-tables.md K-13): `.x` D3DRS_TWEENFACTOR f, `.y` 1 - f.
    pub const TWEEN: u32 = SIZE_BLEND;
    /// Registers in the buffer of a tweening shader.
    pub const SIZE_TWEEN: u32 = TWEEN + 1;
    /// Indexed blending (K-12): `.x` the last slot of `INDEXED_MATRICES` (uint bits), which
    /// every larger index reads.
    pub const INDEXED: u32 = SIZE_TWEEN;
    /// Per matrix slot m, [`INDEXED_STRIDE`] registers from `INDEXED_MATRICES + 8 m`:
    /// WORLDMATRIX(m) * VIEW (4 columns) and its normal matrix (3 columns). The device fills
    /// slots up to the last world matrix that is not the identity and one identity slot after
    /// it ([`crate::ff::vs_constants`]); the buffer ends there.
    pub const INDEXED_MATRICES: u32 = INDEXED + 1;
    pub const INDEXED_STRIDE: u32 = 8;
    /// Registers an indexed-blending shader declares (all 256 slots).
    pub const SIZE_INDEXED: u32 = INDEXED_MATRICES + INDEXED_STRIDE * 256;
}

/// D3DDECLUSAGE values.
pub mod usage {
    pub const POSITION: u8 = 0;
    pub const BLENDWEIGHT: u8 = 1;
    pub const BLENDINDICES: u8 = 2;
    pub const NORMAL: u8 = 3;
    pub const PSIZE: u8 = 4;
    pub const TEXCOORD: u8 = 5;
    pub const TANGENT: u8 = 6;
    pub const BINORMAL: u8 = 7;
    pub const TESSFACTOR: u8 = 8;
    pub const POSITIONT: u8 = 9;
    pub const COLOR: u8 = 10;
    pub const FOG: u8 = 11;
    pub const DEPTH: u8 = 12;
    pub const SAMPLE: u8 = 13;
}

/// The semantic name of a D3DDECLUSAGE (vertex inputs, interpolants).
pub fn usage_name(u: u8) -> &'static str {
    match u {
        usage::POSITION => "POSITION",
        usage::BLENDWEIGHT => "BLENDWEIGHT",
        usage::BLENDINDICES => "BLENDINDICES",
        usage::NORMAL => "NORMAL",
        usage::PSIZE => "PSIZE",
        usage::TEXCOORD => "TEXCOORD",
        usage::TANGENT => "TANGENT",
        usage::BINORMAL => "BINORMAL",
        usage::TESSFACTOR => "TESSFACTOR",
        usage::POSITIONT => "POSITIONT",
        usage::COLOR => "COLOR",
        usage::FOG => "FOG",
        usage::DEPTH => "DEPTH",
        _ => "SAMPLE",
    }
}

/// A D3D9 semantic: (D3DDECLUSAGE, usage index).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Semantic {
    pub usage: u8,
    pub index: u8,
}

impl Semantic {
    pub const fn new(usage: u8, index: u8) -> Self {
        Semantic { usage, index }
    }
}

/// What every vs_1_1..vs_2_x and fixed-function vertex shader outputs (besides
/// `SV_Position`), in this register order (o1..): COLOR0, COLOR1, TEXCOORD0..7, FOG0,
/// PSIZE0 is not part of it (points use the executor's point-size variant).
pub const LEGACY_OUTPUTS: [Semantic; 11] = [
    Semantic::new(usage::COLOR, 0),
    Semantic::new(usage::COLOR, 1),
    Semantic::new(usage::TEXCOORD, 0),
    Semantic::new(usage::TEXCOORD, 1),
    Semantic::new(usage::TEXCOORD, 2),
    Semantic::new(usage::TEXCOORD, 3),
    Semantic::new(usage::TEXCOORD, 4),
    Semantic::new(usage::TEXCOORD, 5),
    Semantic::new(usage::TEXCOORD, 6),
    Semantic::new(usage::TEXCOORD, 7),
    Semantic::new(usage::FOG, 0),
];

/// Texture dimension a sampler is declared (or bound) with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SamplerDim {
    /// Not used by the shader.
    #[default]
    None,
    Tex2D,
    Cube,
    Volume,
}

/// D3DCMPFUNC (1 NEVER .. 8 ALWAYS).
pub mod cmp {
    pub const NEVER: u8 = 1;
    pub const LESS: u8 = 2;
    pub const EQUAL: u8 = 3;
    pub const LESSEQUAL: u8 = 4;
    pub const GREATER: u8 = 5;
    pub const NOTEQUAL: u8 = 6;
    pub const GREATEREQUAL: u8 = 7;
    pub const ALWAYS: u8 = 8;
}

/// Pixel fog applied at the end of a pixel shader (D3D9 applies fog after ps_1_x..2_x
/// shaders and after the fixed-function pixel stage, never after ps_3_0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Fog {
    #[default]
    None,
    /// The fog factor is the interpolated `FOG0.x` (vertex fog, or a vertex shader's oFog).
    Vertex,
    /// Table fog from the pixel's depth (`SV_Position.z`): linear, exp, exp2.
    Linear,
    Exp,
    Exp2,
}

/// Translation variant of a pixel shader (part of the device's shader cache key).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PsVariant {
    /// D3DRS_ALPHATESTENABLE's function (0 = off). When set the shader discards pixels
    /// whose oC0.a fails `alpha FUNC ps_vmm::ALPHA_REF.x`.
    pub alpha_test: u8,
    pub fog: Fog,
    /// Dimensions of the bound textures, for samplers without a `dcl` (ps_1_x).
    pub sampler_dims: [SamplerDim; 8],
    /// D3DSHADE_FLAT: COLOR inputs are not interpolated (`nointerpolation`).
    pub flat: bool,
    /// Point sprites (D3DRS_POINTSPRITEENABLE on a point list): TEXCOORD inputs read the
    /// point coordinate (declared `VMM_POINTCOORD`, see [`POINTCOORD`]).
    pub point_sprite: bool,
    /// Table fog reads the eye depth (`SV_Position.w`) instead of the pixel depth (d3d9-tables.md section M).
    pub fog_w: bool,
    /// Table fog reads the vertex output z (`FOG0.y`) instead of the pixel depth (d3d9-tables.md section M).
    pub fog_z: bool,
    /// ps_1_0..1_3: stages whose D3DTSS_TEXTURETRANSFORMFLAGS has D3DTTFF_PROJECTED; their
    /// `tex` divides the coordinates by w before sampling (0 for later versions).
    pub projected: u8,
    /// Samplers bound to a depth texture (D3DFMT_D16, D24S8,...): their texture loads are hardware
    /// shadow-map lookups, comparing the coordinates' z (after texldp's division by w) against the
    /// stored depth with LESSEQUAL and returning 0 or 1 in all channels (Windows; d3d9-tables.md
    /// section S).
    pub shadow: u8,
    /// Per sampler 0..15, two bits ([`crate::format::one_filled`] << 2n): the bound
    /// texture's missing blue (bit 0) / green (bit 1) channel reads 1.0.
    pub fill: u32,
    /// Samplers 0..7 bound to a texture of [`crate::format::replicates`] (d3d9-tables-o.md
    /// OF-11).
    pub replicate: u8,
}

/// The input name a point-sprite pixel shader gives its texture coordinates (the
/// executor's MSL translator feeds it [[point_coord]]).
pub const POINTCOORD: &str = "VMM_POINTCOORD";

/// The output register of PSIZE in vs_1/vs_2 and fixed-function vertex shaders (after the
/// legacy outputs; the executor's point-list variant reads it as [[point_size]]).
pub const PSIZE_OUTPUT: u32 = 12;

/// Translation variant of a vertex shader.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct VsVariant {
    /// vs_3_0: outputs the pixel shader reads that the shader does not declare (written 0).
    pub extra_outputs: Vec<Semantic>,
    /// User clip planes written as SV_ClipDistance (0 = none; planes 0..n, see
    /// `vs_vmm::CLIP_PLANES`).
    pub clip_planes: u8,
    /// Inputs (bit n = v#n) fed by an unsigned integer vertex element (D3DDECLTYPE_UBYTE4):
    /// the layout hands the shader integer bits, converted to float values at entry
    /// (D3D9 expands UBYTE4 to 0.0..255.0, not normalized).
    pub uint_inputs: u16,
    /// Inputs fed by a signed integer element (D3DDECLTYPE_SHORT2 / SHORT4).
    pub sint_inputs: u16,
}

/// Vertex inputs (bit n = v#n) fed by a packed 10:10:10 element, one 32-bit word the
/// translated shader unpacks at entry ([`crate::sm::translate_vs_packed`]): D3DDECLTYPE_UDEC3
/// reads (x, y, z, 1) unnormalized, DEC3N ((x, y, z) / 511 clamped to -1, 1). A separate
/// argument rather than [`VsVariant`] fields, so the variant's struct literals elsewhere
/// (fuzz harnesses) keep compiling; the device keys its variants on both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PackedInputs {
    pub udec3: u16,
    pub dec3n: u16,
}

/// What the device needs to know about a translated shader.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShaderInfo {
    /// 1 vertex, 0 pixel (like D3D9's version token high word: 0xFFFE vertex, 0xFFFF pixel).
    pub vertex: bool,
    pub major: u8,
    pub minor: u8,
    /// Vertex inputs (signature order = v# registers used).
    pub inputs: Vec<(Semantic, u32)>,
    /// Interpolants: vertex outputs / pixel inputs (excluding position).
    pub varyings: Vec<Semantic>,
    /// 1 + the highest float constant read (VS_/PS_FLOAT_CONSTANTS with relative addressing).
    pub float_constants: u32,
    /// The shader reads `i#` or `b#` registers.
    pub int_bool: bool,
    /// Samplers used (index = sampler register) and their dimension.
    pub samplers: [SamplerDim; 16],
    /// Float `def`s of relatively addressed registers: (register, value).
    pub defs: Vec<(u32, [f32; 4])>,
    /// Pixel shaders: render targets written (bit n = oC n), and whether oDepth is written.
    pub targets: u8,
    pub depth: bool,
}
