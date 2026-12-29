//! The Direct3D 9 fixed-function pipeline as generated DXBC SM5 shaders.
//!
//! The device keeps D3D9's raw state (render states, texture stage states, transforms,
//! material, lights) and, at draw time, reduces it to two small keys:
//! - [`vs_key`] -> [`FfVsKey`] -> [`vs`]: the fixed-function vertex shader (transform,
//!   lighting, texture coordinate generation/transform, vertex fog);
//! - [`ps_key`] -> [`FfPsKey`] -> [`ps`]: the texture stage cascade, specular add, alpha
//!   test and fog.
//!
//! Keys are canonical: a state that cannot change the output (a disabled stage's
//! arguments, the parameters of lights, material colours, matrices, ...) does not change
//! the key, so the device's shader cache stays small. Everything numeric lives in
//! constant buffers: [`vs_constants`] builds the whole `CB_FF` buffer of the vertex shader,
//! [`ps_constants`] fills the fixed-function part of the pixel `CB_VMM` buffer
//! (see [`crate::abi`] for the layouts and the linkage rules).
//!
//! From our specification: the fixed-function choices (stages that read a texture that is not bound,
//! D3DTOP_PREMODULATE, vertex blending, pre-transformed vertices) are specified in
//! docs/specs/d3d9-tables.md section K, and the functions that made them are re-implemented from it.
//! - Point size / point sprites (executor variant), user clip planes, colour keying,
//!   `D3DTSS_TEXCOORDINDEX` on transformed vertices without texture transform.

pub mod d3d;
mod emit;
mod ps;

pub(crate) use emit::fog_factor;
mod vs;

use crate::abi::{Fog, SamplerDim, ff_vs, ps_vmm};
use d3d::{fog as dfog, light as dlight, mcs as dmcs, rs, ta, tci, top, tss, ttff, vbf};

/// A D3D row-vector 4x4 matrix (`m[row][col]`, D3DMATRIX order).
pub type Matrix = [[f32; 4]; 4];

/// The identity matrix.
pub const IDENTITY: Matrix = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// How the vertex declaration delivers the position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Position {
    /// No position element: (0, 0, 0, 1).
    #[default]
    None,
    /// D3DFVF_XYZ(W) / D3DDECLUSAGE_POSITION: transformed by WORLD * VIEW * PROJECTION.
    Xyz,
    /// D3DFVF_XYZRHW / D3DDECLUSAGE_POSITIONT: pixel coordinates, z, 1/w.
    Transformed,
}

/// The fixed-function-relevant elements of the vertex declaration (or FVF).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VertexInputs {
    pub position: Position,
    /// NORMAL0 present.
    pub normal: bool,
    /// COLOR0 (diffuse) present.
    pub diffuse: bool,
    /// COLOR1 (specular) present.
    pub specular: bool,
    /// PSIZE0 present (unused: point size is an executor variant).
    pub psize: bool,
    /// Blend weights present (0..4 components).
    pub blend_weights: u8,
    /// BLENDINDICES0 and how it delivers the indices.
    pub blend_indices: BlendIndices,
    /// POSITION1 and NORMAL1 present (tweening).
    pub position1: bool,
    pub normal1: bool,
    /// TEXCOORDn component count per usage index n (0 = absent).
    pub texcoords: [u8; 8],
}

/// How the vertex delivers its blend matrix indices (BLENDINDICES0, docs/specs/d3d9-tables.md
/// K-12: one byte each, from the lowest byte; K-12d for D3DCOLOR).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BlendIndices {
    #[default]
    None,
    /// An integer element (`D3DDECLTYPE_UBYTE4`, the FVF's `LASTBETA_UBYTE4`; SHORT2, SHORT4):
    /// the input register holds the indices as integers, byte 0 in x.
    Integer,
    /// The FVF's `LASTBETA_D3DCOLOR`: fetched as a D3DCOLOR, x to w are bits 16-23, 8-15, 0-7
    /// and 24-31, each as n / 255; i0 to i3 are bits 24-31, 0-7, 8-15 and 16-23 (K-12d).
    Color,
    /// A declaration's `D3DDECLTYPE_D3DCOLOR` element: every index reads 0, so the vertex
    /// takes WORLDMATRIX(0) alone (K-12d).
    Zero,
    /// Any other type: x to w as fetched, truncated to integers.
    Float,
}

impl BlendIndices {
    /// The delivery of a BLENDINDICES element of D3DDECLTYPE `ty`, in the declaration of an FVF
    /// code (`fvf`) or one the application created.
    pub fn of(ty: u8, fvf: bool) -> BlendIndices {
        use crate::fvf::decltype::*;
        match ty {
            UBYTE4 | SHORT2 | SHORT4 => BlendIndices::Integer,
            D3DCOLOR if fvf => BlendIndices::Color,
            D3DCOLOR => BlendIndices::Zero,
            _ => BlendIndices::Float,
        }
    }
}

impl VertexInputs {
    /// From a vertex declaration: (D3DDECLUSAGE + usage index, component count 1..4 the
    /// declaration type delivers) per element, in declaration order. Usage index 0 only
    /// for position, normal and blend weights; COLOR0/1 are diffuse/specular, POSITION1 and
    /// NORMAL1 the second tweening set. BLENDINDICES0 counts as [`BlendIndices::Integer`] (the
    /// FVF's type); a caller that knows the element's type sets [`BlendIndices::of`] itself.
    pub fn from_decl(elems: &[(crate::abi::Semantic, u8)]) -> VertexInputs {
        use crate::abi::usage;
        let mut v = VertexInputs::default();
        for &(s, n) in elems {
            match (s.usage, s.index) {
                (usage::POSITION, 0) if v.position == Position::None => v.position = Position::Xyz,
                (usage::POSITIONT, 0) => v.position = Position::Transformed,
                (usage::POSITION, 1) => v.position1 = true,
                (usage::NORMAL, 0) => v.normal = true,
                (usage::NORMAL, 1) => v.normal1 = true,
                (usage::BLENDINDICES, 0) => v.blend_indices = BlendIndices::Integer,
                (usage::COLOR, 0) => v.diffuse = true,
                (usage::COLOR, 1) => v.specular = true,
                (usage::PSIZE, 0) => v.psize = true,
                (usage::BLENDWEIGHT, 0) => v.blend_weights = n.min(4),
                (usage::TEXCOORD, i) if i < 8 => v.texcoords[i as usize] = n.clamp(1, 4),
                _ => {}
            }
        }
        v
    }
}

/// D3D9 transforms (D3DTS_*), row-vector matrices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transforms {
    /// D3DTS_WORLD (WORLDMATRIX(0)).
    pub world: Matrix,
    pub view: Matrix,
    pub projection: Matrix,
    /// D3DTS_TEXTURE0..7.
    pub texture: [Matrix; 8],
    /// WORLDMATRIX(1..=3) for vertex blending; None: the device does not blend
    /// (MaxVertexBlendMatrices 0) and draws as if D3DRS_VERTEXBLEND were DISABLE.
    pub blend: Option<[Matrix; 3]>,
}

impl Default for Transforms {
    fn default() -> Self {
        Transforms {
            world: IDENTITY,
            view: IDENTITY,
            projection: IDENTITY,
            texture: [IDENTITY; 8],
            blend: None,
        }
    }
}

/// D3DMATERIAL9.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Material {
    pub diffuse: [f32; 4],
    pub ambient: [f32; 4],
    pub specular: [f32; 4],
    pub emissive: [f32; 4],
    pub power: f32,
}

/// D3DLIGHT9 (world space), for an enabled light.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Light {
    /// D3DLIGHTTYPE: [`d3d::light`] POINT, SPOT, DIRECTIONAL (others are ignored).
    pub ty: u32,
    pub diffuse: [f32; 4],
    pub specular: [f32; 4],
    pub ambient: [f32; 4],
    pub position: [f32; 3],
    pub direction: [f32; 3],
    pub range: f32,
    pub falloff: f32,
    pub attenuation0: f32,
    pub attenuation1: f32,
    pub attenuation2: f32,
    /// Inner and outer cone angles (radians).
    pub theta: f32,
    pub phi: f32,
}

/// Everything the fixed-function pipeline reads, as the device stores it.
#[derive(Clone, Copy, Debug)]
pub struct FfInputs<'a> {
    /// D3DRENDERSTATETYPE-indexed render states (raw DWORDs).
    pub rs: &'a [u32; 256],
    /// D3DTEXTURESTAGESTATETYPE-indexed states per stage (raw DWORDs).
    pub tss: &'a [[u32; 33]; 8],
    pub vertex: VertexInputs,
    /// Dimension of the texture bound to each stage (None = no texture).
    pub textures: [SamplerDim; 8],
    pub transforms: &'a Transforms,
    pub material: &'a Material,
    /// Enabled lights (LightEnable), by light index (the first 8 enabled ones).
    pub lights: &'a [Option<Light>; 8],
    /// Viewport x, y, width, height (pixels), for transformed vertices.
    pub viewport: [f32; 4],
    /// WORLDMATRIX(4) onwards, for indexed blending (K-12); the ones past the slice are the
    /// identity.
    pub more_worlds: &'a [Matrix],
    /// The MaxPointSize the device advertises ([`max_point_size`]): CP-1b clamps each point to
    /// the lower of it and D3DRS_POINTSIZE_MAX.
    pub max_point_size: f32,
}

/// Source of a texture stage's coordinate in the vertex shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TexSource {
    /// Written as 0 (the set D3DTSS_TEXCOORDINDEX names is not in the vertex).
    #[default]
    Zero,
    /// TEXCOORD set n of the vertex.
    Set(u8),
    /// D3DTSS_TCI_CAMERASPACENORMAL: (eye normal, 1).
    Normal,
    /// D3DTSS_TCI_CAMERASPACEPOSITION: eye position.
    Position,
    /// D3DTSS_TCI_CAMERASPACEREFLECTIONVECTOR: reflect(normalize(eye position), normal).
    Reflection,
    /// D3DTSS_TCI_SPHEREMAP.
    SphereMap,
}

/// Vertex fog: what the vertex shader writes to `FOG0.x` (the fog factor, 1 = no fog).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VsFog {
    /// Fog off, or table (pixel) fog: FOG0 = 0, unused.
    #[default]
    None,
    /// FOGVERTEXMODE NONE (or transformed vertices): the specular alpha is the factor.
    SpecularAlpha,
    Linear,
    Exp,
    Exp2,
}

/// The fixed-function vertex shader key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FfVsKey {
    pub position: Position,
    /// The NORMAL input is read (present and needed by lighting or texgen).
    pub normal: bool,
    /// The COLOR0 / COLOR1 inputs are read (else white / (0, 0, 0, 1)).
    pub diffuse: bool,
    pub specular: bool,
    pub lighting: bool,
    pub normalize: bool,
    pub local_viewer: bool,
    /// Lighting computes specular (D3DRS_SPECULARENABLE).
    pub specular_enable: bool,
    /// D3DMCS of diffuse, ambient, specular, emissive (validated: a vertex colour the
    /// vertex lacks is MATERIAL).
    pub mcs: [u8; 4],
    /// Enabled lights by type: point, spot, directional. Their constants are packed in
    /// that order (see [`vs_constants`]).
    pub lights: [u8; 3],
    /// Texture coordinate source per stage (TEXCOORDn output = stage n).
    pub tex: [TexSource; 8],
    pub fog: VsFog,
    /// D3DRS_RANGEFOGENABLE (only with Linear/Exp/Exp2).
    pub range_fog: bool,
    /// Vertex blending: the D3DRS_VERTEXBLEND weight count 1..=3 (blending with that many
    /// plus one matrices), 0 = off ([`blend_count`]).
    pub blend: u8,
    /// With `blend`: the weights the vertex has (up to `blend`); the others read
    /// [`K8A_MISSING_WEIGHT`].
    pub weights: u8,
    /// Indexed blending ([`blend_indices`]): the matrices are the vertex's BLENDINDICES (with
    /// `blend` 0, one matrix of weight 1), read as this says; None = not indexed.
    pub indices: BlendIndices,
    /// Tweening ([`tweening`]) tweens something, and the buffer holds the tween factor: with
    /// `tween_position` POSITION0 and POSITION1 are blended, with `tween_normal` NORMAL0 and
    /// NORMAL1 (K-13b).
    pub tween: bool,
    pub tween_position: bool,
    pub tween_normal: bool,
    /// User clip planes written (the highest enabled plane + 1; pre-transformed
    /// vertices are never clipped).
    pub clip_planes: u8,
    /// A point list: the shader writes PSIZE (D3DRS_POINTSIZE or the vertex's PSIZE,
    /// scaled with distance when D3DRS_POINTSCALEENABLE, clamped to MIN/MAX). Set by
    /// the device per draw (not derived from state).
    pub points: bool,
    /// With `points`: the vertex has a PSIZE element (else D3DRS_POINTSIZE).
    pub psize_input: bool,
}

impl FfVsKey {
    /// The vertex inputs the shader declares (the device builds the input layout from
    /// the vertex declaration's elements with these semantics).
    pub fn inputs(&self) -> Vec<crate::abi::Semantic> {
        use crate::abi::{Semantic, usage};
        let mut v = Vec::new();
        match self.position {
            Position::Xyz => v.push(Semantic::new(usage::POSITION, 0)),
            Position::Transformed => v.push(Semantic::new(usage::POSITIONT, 0)),
            Position::None => {}
        }
        if self.normal {
            v.push(Semantic::new(usage::NORMAL, 0));
        }
        if self.diffuse {
            v.push(Semantic::new(usage::COLOR, 0));
        }
        if self.specular {
            v.push(Semantic::new(usage::COLOR, 1));
        }
        if self.points && self.psize_input {
            v.push(Semantic::new(usage::PSIZE, 0));
        }
        for s in 0..8u8 {
            if self.tex.contains(&TexSource::Set(s)) {
                v.push(Semantic::new(usage::TEXCOORD, s));
            }
        }
        if self.blend > 0 {
            v.push(Semantic::new(usage::BLENDWEIGHT, 0));
        }
        if self.indices != BlendIndices::None {
            v.push(Semantic::new(usage::BLENDINDICES, 0));
        }
        if self.tween_position {
            v.push(Semantic::new(usage::POSITION, 1));
        }
        if self.tween_normal {
            v.push(Semantic::new(usage::NORMAL, 1));
        }
        v
    }
}

/// Canonical "argument not used" value in [`Stage`].
pub const ARG_UNUSED: u8 = 0xff;

/// One texture stage of the pixel key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stage {
    /// D3DTOP of the colour and alpha operations.
    pub cop: u8,
    pub aop: u8,
    /// Colour / alpha arguments 0 (D3DTSS_*ARG0), 1, 2: D3DTA select | COMPLEMENT |
    /// ALPHAREPLICATE, or [`ARG_UNUSED`].
    pub carg: [u8; 3],
    pub aarg: [u8; 3],
    /// D3DTSS_RESULTARG is TEMP.
    pub temp: bool,
    /// Dimension of the sampled texture: None when the stage does not sample, or
    /// samples without a texture bound (reads (0, 0, 0, 1)).
    pub tex: SamplerDim,
    /// D3DTTFF_PROJECTED: coordinates divided by w before sampling.
    pub projected: bool,
}

impl Default for Stage {
    fn default() -> Self {
        Stage {
            cop: top::DISABLE as u8,
            aop: top::DISABLE as u8,
            carg: [ARG_UNUSED; 3],
            aarg: [ARG_UNUSED; 3],
            temp: false,
            tex: SamplerDim::None,
            projected: false,
        }
    }
}

/// The fixed-function pixel shader key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FfPsKey {
    /// Active stages (`stages[..count]`); the rest are default.
    pub stages: [Stage; 8],
    pub count: u8,
    /// D3DRS_SPECULARENABLE: COLOR1.rgb is added after the stages.
    pub specular: bool,
    /// Alpha test function (D3DCMPFUNC), 0 = off (ALWAYS is canonicalized to 0).
    pub alpha_test: u8,
    pub fog: Fog,
    /// Table fog reads the eye depth `SV_Position.w` instead of `SV_Position.z` (d3d9-tables.md section M).
    pub fog_w: bool,
    /// Table fog reads the vertex output z (`FOG0.y`) instead of the pixel depth (d3d9-tables.md section M).
    pub fog_z: bool,
    /// Missing texture channels read as 1.0, per stage (as [`crate::abi::PsVariant::fill`]).
    pub fill: u16,
    /// D3DSHADE_FLAT: colours are not interpolated.
    pub flat: bool,
    /// Point sprites: texture coordinates are the point coordinate (set by the device).
    pub point_sprite: bool,
}

impl FfPsKey {
    /// Texture dimension per stage the shader samples (`t#`/`s#` = stage).
    pub fn textures(&self) -> [SamplerDim; 8] {
        let mut t = [SamplerDim::None; 8];
        for (i, s) in self.stages[..self.count as usize].iter().enumerate() {
            t[i] = s.tex;
        }
        t
    }
}

fn f(bits: u32) -> f32 {
    f32::from_bits(bits)
}

/// The enabled lights in constant order: point, spot, directional.
fn ordered_lights<'a>(i: &FfInputs<'a>) -> Vec<&'a Light> {
    let mut v = Vec::new();
    for kind in [dlight::POINT, dlight::SPOT, dlight::DIRECTIONAL] {
        v.extend(i.lights.iter().flatten().filter(|l| l.ty == kind));
    }
    v
}

fn tex_source(i: &FfInputs, stage: usize) -> TexSource {
    let v = i.tss[stage][tss::TEXCOORDINDEX];
    match v & 0xffff_0000 {
        tci::PASSTHRU => {
            let set = (v & 0xffff) as usize;
            if set < 8 && i.vertex.texcoords[set] > 0 {
                TexSource::Set(set as u8)
            } else {
                TexSource::Zero
            }
        }
        tci::CAMERASPACENORMAL => TexSource::Normal,
        tci::CAMERASPACEPOSITION => TexSource::Position,
        tci::CAMERASPACEREFLECTIONVECTOR => TexSource::Reflection,
        tci::SPHEREMAP => TexSource::SphereMap,
        _ => TexSource::Zero,
    }
}

/// Reduce the vertex-side state to the vertex shader key.
pub fn vs_key(i: &FfInputs) -> FfVsKey {
    let r = i.rs;
    let vx = &i.vertex;
    let transformed = vx.position == Position::Transformed;
    let lighting = !transformed && r[rs::LIGHTING] != 0;
    let tex: [TexSource; 8] = std::array::from_fn(|s| tex_source(i, s));
    let tex_normal = tex.iter().any(|t| {
        matches!(
            t,
            TexSource::Normal | TexSource::Reflection | TexSource::SphereMap
        )
    });
    let normal = vx.normal && (lighting || tex_normal);
    let mut lights = [0u8; 3];
    if lighting {
        for l in i.lights.iter().flatten() {
            match l.ty {
                dlight::POINT => lights[0] += 1,
                dlight::SPOT => lights[1] += 1,
                dlight::DIRECTIONAL => lights[2] += 1,
                _ => {}
            }
        }
    }
    let specular_enable = lighting && r[rs::SPECULARENABLE] != 0;
    let any_light = lights.iter().any(|&n| n > 0);
    let local_viewer = specular_enable && normal && any_light && r[rs::LOCALVIEWER] != 0;
    let validate = |src: u32| -> u8 {
        match src {
            dmcs::COLOR1 if vx.diffuse => dmcs::COLOR1 as u8,
            dmcs::COLOR2 if vx.specular => dmcs::COLOR2 as u8,
            _ => dmcs::MATERIAL as u8,
        }
    };
    let mut mcs = [0u8; 4];
    if lighting && r[rs::COLORVERTEX] != 0 {
        mcs = [
            validate(r[rs::DIFFUSEMATERIALSOURCE]),
            validate(r[rs::AMBIENTMATERIALSOURCE]),
            validate(r[rs::SPECULARMATERIALSOURCE]),
            validate(r[rs::EMISSIVEMATERIALSOURCE]),
        ];
        if !specular_enable {
            mcs[2] = 0;
        }
    }
    // FG-2 and FG-5: vertex fog only with fog on and no table mode; FG-6c pre-transformed and
    // FG-6b FOGVERTEXMODE NONE take the specular alpha; FG-6a range fog for the formulas only
    let (fog, range_fog) = match table_mode(r) {
        _ if r[rs::FOGENABLE] == 0 => (VsFog::None, false),
        Some(_) => (VsFog::None, false),
        None => {
            let fog = match r[rs::FOGVERTEXMODE] {
                _ if transformed => VsFog::SpecularAlpha,
                dfog::EXP => VsFog::Exp,
                dfog::EXP2 => VsFog::Exp2,
                dfog::LINEAR => VsFog::Linear,
                _ => VsFog::SpecularAlpha,
            };
            (
                fog,
                fog != VsFog::SpecularAlpha && r[rs::RANGEFOGENABLE] != 0,
            )
        }
    };
    let uses = |c: u32| mcs.contains(&(c as u8));
    let diffuse = vx.diffuse && (!lighting || uses(dmcs::COLOR1));
    let specular =
        vx.specular && (!specular_enable || uses(dmcs::COLOR2) || fog == VsFog::SpecularAlpha);
    let blend = blend_count(i);
    let tween_position = tweening(i) && k13b_tweens(vx.position1);
    let tween_normal = tweening(i) && normal && k13b_tweens(vx.normal1);
    FfVsKey {
        position: vx.position,
        normal,
        diffuse,
        specular,
        lighting,
        normalize: k10b_normalizes(normal, r),
        local_viewer,
        specular_enable,
        mcs,
        lights,
        tex,
        fog,
        range_fog,
        blend,
        weights: vx.blend_weights.min(blend),
        indices: blend_indices(i),
        tween: tween_position || tween_normal,
        tween_position,
        tween_normal,
        clip_planes: if transformed {
            0
        } else {
            clip_plane_count(r[crate::rs::d3drs::CLIPPLANEENABLE])
        },
        points: false,
        psize_input: false,
    }
}

/// The weight count the vertex shader blends with (docs/specs/d3d9-tables.md K-8, K-11):
/// `D3DVBF_nWEIGHTS` gives n (1 to 3) when the device offers blending
/// ([`Transforms::blend`], `VMMATE_D3D9_CAPS=1`) for an untransformed position, as K-8a says
/// for the vertex's weights; every other `D3DRS_VERTEXBLEND` value (`DISABLE`, `0WEIGHTS`)
/// and a device without blending give 0, `WORLDMATRIX(0)` alone.
pub fn blend_count(i: &FfInputs) -> u8 {
    if i.transforms.blend.is_none() || i.vertex.position == Position::Transformed {
        return 0;
    }
    match i.rs[rs::VERTEXBLEND] {
        n @ 1..=3 => k8a_weight_count(i.vertex.blend_weights, n as u8),
        _ => 0,
    }
}

/// K-8a [NEEDS-SOURCE; retained: the declaration's fill of missing components with 0, MS
/// "D3DDECLTYPE"]: what a blend weight the vertex's element lacks reads, so matrix n gets 1 minus
/// the weights present.
pub const K8A_MISSING_WEIGHT: f32 = 0.0;

/// K-8a [NEEDS-SOURCE; retained: build A's answer without the element]: the weight count mode
/// `D3DVBF_nWEIGHTS` blends with for a vertex with `present` weights: n, its missing weights
/// reading [`K8A_MISSING_WEIGHT`], and 0 (WORLDMATRIX(0) alone) without a blend weight element.
fn k8a_weight_count(present: u8, n: u8) -> u8 {
    if present == 0 { 0 } else { n }
}

/// K-10a [NEEDS-SOURCE; retained: Microsoft's "inverse world-view"]: the matrix of blend matrix
/// i, WORLDMATRIX(i) x VIEW. Positions are blended after it (K-9) and normals go through the
/// transpose of its inverse ([`k10c_blend_normal_matrix`]).
fn k10a_world_view(world: &Matrix, view: &Matrix) -> Matrix {
    mul(world, view)
}

/// K-10b [NEEDS-SOURCE; retained]: whether the eye normal is normalized: D3DRS_NORMALIZENORMALS
/// decides, lighting on or off (a generated camera-space normal is the lit one).
fn k10b_normalizes(normal: bool, r: &[u32; 256]) -> bool {
    normal && r[rs::NORMALIZENORMALS] != 0
}

/// K-10 and K-10c [NEEDS-SOURCE; retained: OWN]: the normal matrix of a blend term, the transpose
/// of its world-view matrix's 4 x 4 inverse (for an affine matrix, the inverse transpose of its
/// 3 x 3 part), as three registers; a matrix with no inverse gives (0, 0, 0) for every normal.
fn k10c_blend_normal_matrix(wv: &Matrix) -> [[f32; 4]; 3] {
    let inv = if affine(wv) {
        inverse3(wv)
    } else {
        inverse4(wv)
    };
    inv.map_or([[0.0; 4]; 3], |inv| inv.map(|r| [r[0], r[1], r[2], 0.0]))
}

/// K-12a [NEEDS-SOURCE; retained]: whether indexing applies to a mode blending `weights` weights
/// ([`blend_count`]): `D3DVBF_DISABLE` uses WORLDMATRIX(0) and is not indexed, `0WEIGHTS` uses
/// WORLDMATRIX(i0) with weight 1.
fn k12a_indexes(vertex_blend: u32, weights: u8) -> bool {
    weights > 0 || vertex_blend == vbf::ZERO_WEIGHTS
}

/// K-12b [NEEDS-SOURCE; retained: the initial value of every transform]: what an index naming a
/// world matrix that was never set blends with.
pub const K12B_UNSET_WORLD: Matrix = IDENTITY;

/// K-13a [NEEDS-SOURCE; retained: no clamping, as for K-8's weights]: the tween factor of
/// D3DRS_TWEENFACTOR's bits.
fn k13a_tween_factor(bits: u32) -> f32 {
    f(bits)
}

/// K-13b [NEEDS-SOURCE; retained]: whether a tweened element (POSITION, NORMAL) tweens, given
/// whether the declaration has its set 1: a missing set 1 counts as equal to set 0, so the
/// element keeps its untweened value.
fn k13b_tweens(set1: bool) -> bool {
    set1
}

/// Indexed blending (docs/specs/d3d9-tables.md K-12): with D3DRS_INDEXEDVERTEXBLENDENABLE the
/// matrices of [`blend_count`]'s blend, or the one matrix of `D3DVBF_0WEIGHTS`, are
/// WORLDMATRIX(i0) to (in), the vertex's indices. Only where the device blends (K-11), for an
/// untransformed vertex with BLENDINDICES0; `DISABLE` and `TWEENING` do not index, and a
/// vertex without indices blends as K-8 says.
pub fn blend_indices(i: &FfInputs) -> BlendIndices {
    if i.transforms.blend.is_none()
        || i.rs[rs::INDEXEDVERTEXBLENDENABLE] == 0
        || i.vertex.position == Position::Transformed
        || !k12a_indexes(i.rs[rs::VERTEXBLEND], blend_count(i))
    {
        return BlendIndices::None;
    }
    i.vertex.blend_indices
}

/// Tweening (K-13): `D3DVBF_TWEENING` blends POSITION0 and POSITION1 (and NORMAL0 and NORMAL1)
/// by D3DRS_TWEENFACTOR before WORLDMATRIX(0) and lighting, each element as K-13b says. Only
/// where the device blends (K-11), for a vertex with POSITION0.
pub fn tweening(i: &FfInputs) -> bool {
    i.transforms.blend.is_some()
        && i.rs[rs::VERTEXBLEND] == vbf::TWEENING
        && i.vertex.position == Position::Xyz
}

/// D3DTS_WORLDMATRIX(m) as the inputs hold it.
fn world_matrix(i: &FfInputs, m: usize) -> Matrix {
    match m {
        0 => i.transforms.world,
        1..=3 => i.transforms.blend.map_or(IDENTITY, |b| b[m - 1]),
        _ => i
            .more_worlds
            .get(m - 4)
            .copied()
            .unwrap_or(K12B_UNSET_WORLD),
    }
}

/// Planes the shaders write for a D3DRS_CLIPPLANEENABLE mask: up to the highest enabled.
pub fn clip_plane_count(mask: u32) -> u8 {
    (32 - (mask & 0x3f).leading_zeros()) as u8
}

/// A valid D3DTOP (DISABLE for anything unknown).
fn valid_op(op: u32) -> u32 {
    if (top::DISABLE..=top::LERP).contains(&op) {
        op
    } else {
        top::DISABLE
    }
}

fn is_tex(a: u8) -> bool {
    a != ARG_UNUSED && u32::from(a) & ta::SELECTMASK == ta::TEXTURE
}

/// K-2 [TODAY; NEEDS-SOURCE: WARP treats such a stage as disabled, alpha included, and reads the
/// missing texture's alpha as 0 in an alpha operation; a GPU record decides]: whether an operation
/// at a stage with no texture gives CURRENT (its colour, or its alpha for an alpha operation)
/// because it reads `D3DTA_TEXTURE` as one of the arguments it uses (`used`). An argument the
/// operation does not use changes nothing.
fn untextured_texture_arg_gives_current(used: &[usize], args: [u32; 3]) -> bool {
    used.iter()
        .any(|&k| args[k] & ta::SELECTMASK == ta::TEXTURE)
}

/// K-3 [TODAY; NEEDS-SOURCE: WARP takes that alpha as 0 and gives 0x00000000 for both bump
/// operations; a GPU record decides]: the operations that read the stage's texture without naming
/// it, at a stage with no texture. BLENDTEXTUREALPHA and BLENDTEXTUREALPHAPM take the texture's
/// alpha as `.0` (1, so they give arg1); BUMPENVMAP and BUMPENVMAPLUMINANCE give CURRENT when `.1`.
pub(super) fn untextured_implicit_reads() -> (f32, bool) {
    (1.0, true)
}

/// K-5, first group [TODAY; WARP gives CURRENT's alpha, a driver answer to operations Microsoft
/// does not define for alpha]: as an alpha operation, MODULATEALPHA_ADDCOLOR to
/// MODULATEINVCOLOR_ADDALPHA apply their formula with every channel taken as alpha (0x90 in
/// layout L4 at stage 0). Returns the operation the alpha stage computes.
fn colour_only_op_as_alpha(op: u32) -> u32 {
    op
}

/// The canonical colour (`alpha` false) or alpha operation of a stage and the arguments it
/// reads, [`ARG_UNUSED`] for the others (docs/specs/d3d9-tables.md K.1). An operation uses arg1
/// for SELECTARG1 and PREMODULATE (K-4: its output is arg1), arg2 for SELECTARG2, arg0 to arg2 for
/// MULTIPLYADD and LERP, and arg1 and arg2 otherwise. At a stage with no texture, K-2 and K-3
/// decide; BUMPENVMAP and BUMPENVMAPLUMINANCE as alpha operations give CURRENT's alpha (K-5, WARP
/// agrees); the colour-only operations as alpha operations follow K-5's first group. An alpha
/// argument's ALPHAREPLICATE changes nothing.
fn stage_op(op: u32, args: [u32; 3], has_tex: bool, alpha: bool) -> (u8, [u8; 3]) {
    let current = (
        top::SELECTARG1 as u8,
        [ARG_UNUSED, ta::CURRENT as u8, ARG_UNUSED],
    );
    let bump = matches!(op, top::BUMPENVMAP | top::BUMPENVMAPLUMINANCE);
    let used: &[usize] = match op {
        top::DISABLE => &[],
        top::SELECTARG1 | top::PREMODULATE => &[1],
        top::SELECTARG2 => &[2],
        top::MULTIPLYADD | top::LERP => &[0, 1, 2],
        _ => &[1, 2],
    };
    if !has_tex && untextured_texture_arg_gives_current(used, args) {
        return current;
    }
    if bump && (alpha || !has_tex && untextured_implicit_reads().1) {
        return current;
    }
    let op =
        if alpha && (top::MODULATEALPHA_ADDCOLOR..=top::MODULATEINVCOLOR_ADDALPHA).contains(&op) {
            colour_only_op_as_alpha(op)
        } else {
            op
        };
    let kept: &[usize] = if bump { &[] } else { used };
    // K-4a lets the device keep or drop ALPHAREPLICATE on an alpha argument (the pixel is the
    // same); we drop it so that two such states share one pixel shader key.
    let modifiers = if alpha {
        ta::SELECTMASK | ta::COMPLEMENT
    } else {
        ta::SELECTMASK | ta::COMPLEMENT | ta::ALPHAREPLICATE
    };
    let mut out = [ARG_UNUSED; 3];
    for &k in kept {
        out[k] = (args[k] & modifiers) as u8;
    }
    (op as u8, out)
}

/// The device's largest point size, D3DCAPS9.MaxPointSize in the caps switch's state: 511 with
/// `VMMATE_D3D9_CAPS=1` and 256 without (d3d9-tables.md CP-1 row 44, CP-1b).
pub fn max_point_size(caps_switch: bool) -> f32 {
    if caps_switch { 511.0 } else { 256.0 }
}

/// Is `projection` a perspective matrix (its fourth column is not (0, 0, 0, 1))?
pub fn perspective(p: &Matrix) -> bool {
    p[0][3] != 0.0 || p[1][3] != 0.0 || p[2][3] != 0.0 || p[3][3] != 1.0
}

/// The table fog formula of D3DRS_FOGTABLEMODE (FG-5): None for `D3DFOG_NONE` (vertex fog).
/// Other values than the four of FG-1 act as NONE (FG-1).
pub fn table_mode(r: &[u32; 256]) -> Option<Fog> {
    match r[rs::FOGTABLEMODE] {
        dfog::EXP => Some(Fog::Exp),
        dfog::EXP2 => Some(Fog::Exp2),
        dfog::LINEAR => Some(Fog::Linear),
        _ => None,
    }
}

/// FG-7a: table fog reads the pixel's w (w-fog) when the projection is not affine, with any
/// vertex processing; FG-7b otherwise (the device z).
pub fn fog_w(fog: Fog, projection: &Matrix) -> bool {
    matches!(fog, Fog::Linear | Fog::Exp | Fog::Exp2) && perspective(projection)
}

/// FG-1 and FG-3a: the fog registers (start, end, density, 1 / (end - start)) of
/// [`ff_vs::FOG_PARAMS`] and [`ps_vmm::FOG_PARAMS`], the last 0 when end = start, which the
/// generated linear fog reads as a step at start (FG-3a).
pub fn fog_params(r: &[u32; 256]) -> [f32; 4] {
    let (start, end) = (f(r[rs::FOGSTART]), f(r[rs::FOGEND]));
    let inv = if end == start {
        0.0
    } else {
        1.0 / (end - start)
    };
    [start, end, f(r[rs::FOGDENSITY]), inv]
}

/// Reduce the pixel-side state to the pixel shader key. `alpha_test` is
/// D3DRS_ALPHAFUNC when D3DRS_ALPHATESTENABLE is set (else 0); `fog` is the pixel fog
/// the device chose (Vertex for vertex fog, Linear/Exp/Exp2 for FOGTABLEMODE).
pub fn ps_key(i: &FfInputs, alpha_test: u8, fog: Fog) -> FfPsKey {
    let mut key = FfPsKey::default();
    let mut n = 0;
    for s in 0..8 {
        let st = &i.tss[s];
        let cop0 = valid_op(st[tss::COLOROP]);
        if cop0 == top::DISABLE {
            break;
        }
        let has_tex = i.textures[s] != SamplerDim::None;
        let (cop, carg) = stage_op(
            cop0,
            [st[tss::COLORARG0], st[tss::COLORARG1], st[tss::COLORARG2]],
            has_tex,
            false,
        );
        let (aop, aarg) = if u32::from(cop) == top::DOTPRODUCT3 {
            (cop, carg)
        } else {
            stage_op(
                valid_op(st[tss::ALPHAOP]),
                [st[tss::ALPHAARG0], st[tss::ALPHAARG1], st[tss::ALPHAARG2]],
                has_tex,
                true,
            )
        };
        let implicit = |op: u8| {
            matches!(
                u32::from(op),
                top::BLENDTEXTUREALPHA
                    | top::BLENDTEXTUREALPHAPM
                    | top::BUMPENVMAP
                    | top::BUMPENVMAPLUMINANCE
            )
        };
        // after a PREMODULATE stage, this stage's texture premultiplies its CURRENT (K-4)
        let premodulated = s > 0 && {
            let p = &key.stages[s - 1];
            u32::from(p.cop) == top::PREMODULATE || u32::from(p.aop) == top::PREMODULATE
        };
        let samples = carg.iter().chain(&aarg).any(|&a| is_tex(a))
            || implicit(cop)
            || implicit(aop)
            || premodulated;
        let tex = if samples {
            i.textures[s]
        } else {
            SamplerDim::None
        };
        key.stages[s] = Stage {
            cop,
            aop,
            carg,
            aarg,
            temp: st[tss::RESULTARG] == ta::TEMP,
            tex,
            projected: tex != SamplerDim::None && ps_divides(None, st[tss::TEXTURETRANSFORMFLAGS]),
        };
        n += 1;
    }
    key.count = n as u8;
    key.specular = i.rs[rs::SPECULARENABLE] != 0;
    key.alpha_test = match alpha_test {
        1..=7 => alpha_test,
        _ => 0,
    };
    key.fog = fog;
    // FG-7a: table fog is w-fog when the projection's fourth column is not (0, 0, 0, 1)
    key.fog_w = fog_w(fog, &i.transforms.projection);
    key.flat = i.rs[rs::SHADEMODE] == d3d::shade::FLAT;
    key
}

/// `a * b` (row-vector convention: v * a * b).
pub fn mul(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..4).map(|k| a[r][k] * b[k][c]).sum()))
}

/// Column `c` of `m`, i.e. the register for `dp4(v, column)`.
fn column(m: &Matrix, c: usize) -> [f32; 4] {
    [m[0][c], m[1][c], m[2][c], m[3][c]]
}

/// Whether a world-view matrix is affine: `_14`, `_24` and `_34` 0 and `_44` 1.
fn affine(wv: &Matrix) -> bool {
    wv[0][3] == 0.0 && wv[1][3] == 0.0 && wv[2][3] == 0.0 && wv[3][3] == 1.0
}

/// K-10d [NEEDS-SOURCE; retained: K-10's 4 x 4 rule for one matrix of weight 1]: the normal
/// matrix of an unblended vertex's world-view matrix as three registers. Normals transform by
/// inverse(WV)^T, so the columns are the rows of the inverse: the 4 x 4 inverse's upper 3 x 3
/// for a matrix that is not affine, the 3 x 3 inverse for an affine one (the two agree there),
/// and [`k10e_singular_normal_matrix`] when it has none. Blend terms use
/// [`k10c_blend_normal_matrix`].
fn k10d_unblended_normal_matrix(wv: &Matrix) -> [[f32; 4]; 3] {
    let inv = if affine(wv) {
        inverse3(wv)
    } else {
        inverse4(wv)
    };
    inv.unwrap_or_else(k10e_singular_normal_matrix)
        .map(|r| [r[0], r[1], r[2], 0.0])
}

/// K-10e: the normal of an unblended vertex whose world-view matrix is singular is not
/// transformed: the identity.
fn k10e_singular_normal_matrix() -> [[f32; 3]; 3] {
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
}

/// The upper-left 3 x 3 of the 4 x 4 inverse of `m` (None when singular), by Gauss-Jordan
/// elimination with partial pivoting in f64.
fn inverse4(m: &Matrix) -> Option<[[f32; 3]; 3]> {
    let mut a: [[f64; 8]; 4] = std::array::from_fn(|r| {
        std::array::from_fn(|c| {
            if c < 4 {
                f64::from(m[r][c])
            } else if c - 4 == r {
                1.0
            } else {
                0.0
            }
        })
    });
    for col in 0..4 {
        let p = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs()))?;
        if a[p][col] == 0.0 || !a[p][col].is_finite() {
            return None;
        }
        a.swap(col, p);
        let d = a[col][col];
        a[col].iter_mut().for_each(|x| *x /= d);
        for r in 0..4 {
            if r != col {
                let f = a[r][col];
                let pivot = a[col];
                a[r].iter_mut().zip(pivot).for_each(|(x, p)| *x -= f * p);
            }
        }
    }
    let inv: [[f32; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| a[r][c + 4] as f32));
    inv.iter().flatten().all(|x| x.is_finite()).then_some(inv)
}

/// The 3x3 inverse of the upper-left of `m` (None when singular).
fn inverse3(m: &Matrix) -> Option<[[f32; 3]; 3]> {
    let a = |r: usize, c: usize| m[r][c];
    let c00 = a(1, 1) * a(2, 2) - a(1, 2) * a(2, 1);
    let c01 = a(1, 2) * a(2, 0) - a(1, 0) * a(2, 2);
    let c02 = a(1, 0) * a(2, 1) - a(1, 1) * a(2, 0);
    let det = a(0, 0) * c00 + a(0, 1) * c01 + a(0, 2) * c02;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let d = 1.0 / det;
    Some([
        [
            c00 * d,
            (a(0, 2) * a(2, 1) - a(0, 1) * a(2, 2)) * d,
            (a(0, 1) * a(1, 2) - a(0, 2) * a(1, 1)) * d,
        ],
        [
            c01 * d,
            (a(0, 0) * a(2, 2) - a(0, 2) * a(2, 0)) * d,
            (a(0, 2) * a(1, 0) - a(0, 0) * a(1, 2)) * d,
        ],
        [
            c02 * d,
            (a(0, 1) * a(2, 0) - a(0, 0) * a(2, 1)) * d,
            (a(0, 0) * a(1, 1) - a(0, 1) * a(1, 0)) * d,
        ],
    ])
}

/// The matrix the fixed-function vertex shader applies to a stage's texture coordinate
/// (output element k is the coordinate dotted with column k), for the stage's matrix `m`, its
/// `D3DTSS_TEXTURETRANSFORMFLAGS` value `flags` and an input of `coords` elements. The shader
/// reads the coordinate as a 4-vector: the elements the vertex supplies, then the input
/// defaults (0, 0, 0, 1). Generated coordinates (TT-5) are a supplied coordinate of 3 elements,
/// (g1, g2, g3, 1) to the shader (TT-12g). A set the vertex does not supply never reaches this
/// matrix: the shader writes (0, 0, 0, 0) for it, every count and flag ([`TexSource::Zero`],
/// TT-12f). docs/specs/d3d9-tables.md sections C and C.2, with c the count (`flags & 0xff`)
/// and P `D3DTTFF_PROJECTED`:
///
/// - c = 0 (`D3DTTFF_DISABLE`) or 1, with or without P (TT-12b, TODAY; it makes TT-1 precise):
///   no matrix; the elements the vertex supplies pass, every later one is 0, w included. With
///   P, w is the last supplied element, which the pixel stage divides by.
/// - c = 2 to 4 (TT-2, TT-12a): the coordinate times `m` as a row vector, elements 1 to c
///   kept. A coordinate of n < 4 elements is multiplied as (e1 .. en, 1, 0 ..): the default
///   w's 1 takes row n of `m` (TT-6). Elements past c are 0 (TT-7); with P, w is element c
///   (TT-3).
/// - c above 4, with or without P: the identity (TT-12e keeps TT-8's choice, unconfirmed); the
///   pixel stage still divides by w when P is set.
pub fn texture_matrix(m: &Matrix, flags: u32, coords: u32) -> Matrix {
    let count = (flags & 0xff) as usize;
    let projected = flags & ttff::PROJECTED != 0;
    let n = coords.clamp(1, 4) as usize;
    let one = |b: bool| if b { 1.0 } else { 0.0 };
    match count {
        0 | 1 => std::array::from_fn(|i| {
            std::array::from_fn(|k| match k {
                3 if projected => one(i == n - 1),
                _ if k < n => one(i == k),
                _ => 0.0,
            })
        }),
        2..=4 => {
            let rows: Matrix = std::array::from_fn(|i| match i {
                _ if i < n => m[i],
                3 => m[n],
                _ => [0.0; 4],
            });
            std::array::from_fn(|i| {
                std::array::from_fn(|k| match k {
                    _ if k < count => rows[i][k],
                    3 if projected => rows[i][count - 1],
                    _ => 0.0,
                })
            })
        }
        _ => IDENTITY,
    }
}

/// Whether the pixel stage divides a stage's coordinate by its w (TT-3, TT-11, TT-12c): only
/// with `D3DTTFF_PROJECTED` in `flags`, whatever the count, and only for the fixed-function
/// pixel pipeline (`ps_version` None) and ps_1_0 to ps_1_3. ps_1_4 projects with `_dz` and
/// `_dw`, and from ps_2_0 on `texld` does not divide. Where the pixel stage divides, an element
/// that is 0 stays 0, so 0 / 0 gives 0 and a missing set samples at (0, 0) (TT-12f, TT-12g).
pub fn ps_divides(ps_version: Option<(u8, u8)>, flags: u32) -> bool {
    flags & ttff::PROJECTED != 0 && matches!(ps_version, None | Some((1, 0..=3)))
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l == 0.0 { v } else { v.map(|x| x / l) }
}

/// The whole `CB_FF` buffer of the vertex shader ([`ff_vs::SIZE`] registers).
pub fn vs_constants(i: &FfInputs) -> Vec<[f32; 4]> {
    let mut c = vec![[0.0f32; 4]; ff_vs::SIZE as usize];
    let t = i.transforms;
    let wv = mul(&t.world, &t.view);
    let wvp = mul(&wv, &t.projection);
    let at = |r: u32| r as usize;
    for k in 0..4 {
        c[at(ff_vs::WORLD_VIEW_PROJ) + k] = column(&wvp, k);
        c[at(ff_vs::WORLD_VIEW) + k] = column(&wv, k);
    }
    let n = k10d_unblended_normal_matrix(&wv);
    c[at(ff_vs::NORMAL_MATRIX)..at(ff_vs::NORMAL_MATRIX) + 3].copy_from_slice(&n);
    c[at(ff_vs::FOG_PARAMS)] = fog_params(i.rs);
    let indices = blend_indices(i);
    if let Some(worlds) = t
        .blend
        .filter(|_| blend_count(i) > 0 || indices != BlendIndices::None)
    {
        c.resize(ff_vs::SIZE_BLEND as usize, [0.0; 4]);
        for k in 0..4 {
            c[at(ff_vs::PROJECTION) + k] = column(&t.projection, k);
        }
        let n = k10c_blend_normal_matrix(&k10a_world_view(&t.world, &t.view));
        c[at(ff_vs::NORMAL_MATRIX)..at(ff_vs::NORMAL_MATRIX) + 3].copy_from_slice(&n);
        for (m, w) in worlds.iter().enumerate() {
            let wv = k10a_world_view(w, &t.view);
            for k in 0..4 {
                c[at(ff_vs::BLEND_WORLD_VIEW) + 4 * m + k] = column(&wv, k);
            }
            let b = at(ff_vs::BLEND_NORMAL) + 3 * m;
            c[b..b + 3].copy_from_slice(&k10c_blend_normal_matrix(&wv));
        }
    }
    if tweening(i) && vs_key(i).tween {
        c.resize(ff_vs::SIZE_TWEEN as usize, [0.0; 4]);
        let f = k13a_tween_factor(i.rs[rs::TWEENFACTOR]);
        c[at(ff_vs::TWEEN)] = [f, 1.0 - f, 0.0, 0.0];
    }
    if indices != BlendIndices::None {
        // slots up to the last matrix that is not K-12b's unset one, and one unset slot after it
        // that every larger index reads
        let last = (0..256)
            .rev()
            .find(|&m| world_matrix(i, m) != K12B_UNSET_WORLD);
        let slots = last.map_or(1, |m| (m + 2).min(256));
        let stride = ff_vs::INDEXED_STRIDE as usize;
        c.resize(at(ff_vs::INDEXED_MATRICES) + stride * slots, [0.0; 4]);
        c[at(ff_vs::INDEXED)] = [f32::from_bits(slots as u32 - 1), 0.0, 0.0, 0.0];
        for m in 0..slots {
            let wv = k10a_world_view(&world_matrix(i, m), &t.view);
            let b = at(ff_vs::INDEXED_MATRICES) + stride * m;
            for k in 0..4 {
                c[b + k] = column(&wv, k);
            }
            c[b + 4..b + 7].copy_from_slice(&k10c_blend_normal_matrix(&wv));
        }
    }
    let [vx, vy, vw, vh] = i.viewport;
    let (vw, vh) = (
        if vw == 0.0 { 1.0 } else { vw },
        if vh == 0.0 { 1.0 } else { vh },
    );
    c[at(ff_vs::VIEWPORT)] = [
        2.0 / vw,
        -2.0 / vh,
        -1.0 - 2.0 * vx / vw,
        1.0 + 2.0 * vy / vh,
    ];
    let m = i.material;
    c[at(ff_vs::MATERIAL_DIFFUSE)] = m.diffuse;
    c[at(ff_vs::MATERIAL_AMBIENT)] = m.ambient;
    c[at(ff_vs::MATERIAL_SPECULAR)] = m.specular;
    c[at(ff_vs::MATERIAL_EMISSIVE)] = m.emissive;
    c[at(ff_vs::MATERIAL_POWER)] = [m.power, 0.0, 0.0, 0.0];
    c[at(ff_vs::GLOBAL_AMBIENT)] = d3d::color(i.rs[rs::AMBIENT]);
    let v = &t.view;
    for (n, l) in ordered_lights(i).into_iter().enumerate() {
        let b = at(ff_vs::LIGHTS + n as u32 * ff_vs::LIGHT_REGISTERS);
        let p = l.position;
        let pos: [f32; 3] =
            std::array::from_fn(|k| p[0] * v[0][k] + p[1] * v[1][k] + p[2] * v[2][k] + v[3][k]);
        let d = l.direction;
        let dir = normalize3(std::array::from_fn(|k| {
            d[0] * v[0][k] + d[1] * v[1][k] + d[2] * v[2][k]
        }));
        c[b] = l.diffuse;
        c[b + 1] = l.specular;
        c[b + 2] = l.ambient;
        c[b + 3] = [pos[0], pos[1], pos[2], 1.0];
        c[b + 4] = [dir[0], dir[1], dir[2], 0.0];
        c[b + 5] = [l.range, l.attenuation0, l.attenuation1, l.attenuation2];
        c[b + 6] = [l.falloff, (l.theta / 2.0).cos(), (l.phi / 2.0).cos(), 0.0];
    }
    for s in 0..8 {
        let coords = match tex_source(i, s) {
            TexSource::Set(n) => u32::from(i.vertex.texcoords[n as usize]),
            TexSource::Zero => 0,
            _ => 3,
        };
        let m = texture_matrix(&t.texture[s], i.tss[s][tss::TEXTURETRANSFORMFLAGS], coords);
        for k in 0..4 {
            c[at(ff_vs::TEXTURE_MATRICES) + 4 * s + k] = column(&m, k);
        }
    }
    use crate::rs::d3drs as r;
    c[at(ff_vs::POINT_SIZE)] = [
        f(i.rs[r::POINTSIZE]),
        f(i.rs[r::POINTSIZE_MIN]),
        f(i.rs[r::POINTSIZE_MAX]).min(i.max_point_size),
        i.viewport[3],
    ];
    c[at(ff_vs::POINT_SCALE)] = [
        f(i.rs[r::POINTSCALE_A]),
        f(i.rs[r::POINTSCALE_B]),
        f(i.rs[r::POINTSCALE_C]),
        if i.rs[r::POINTSCALEENABLE] != 0 {
            1.0
        } else {
            0.0
        },
    ];
    c
}

/// Fill the fixed-function registers of the pixel `CB_VMM` buffer (TEXTURE_FACTOR,
/// STAGE_CONSTANT, BUMP_MATRIX, BUMP_LUMINANCE); `out` has [`ps_vmm::SIZE`] registers.
/// The device fills ALPHA_REF and FOG_*.
pub fn ps_constants(i: &FfInputs, out: &mut [[f32; 4]]) {
    ps_stage_constants(i.rs, i.tss, out);
}

/// [`ps_constants`] from the render and stage states alone (all it reads), for a caller that has
/// no other fixed-function inputs at hand.
pub fn ps_stage_constants(rs_: &[u32; 256], tss_: &[[u32; 33]; 8], out: &mut [[f32; 4]]) {
    out[ps_vmm::TEXTURE_FACTOR as usize] = d3d::color(rs_[rs::TEXTUREFACTOR]);
    for (s, st) in tss_.iter().enumerate() {
        out[ps_vmm::STAGE_CONSTANT as usize + s] = d3d::color(st[tss::CONSTANT]);
        out[ps_vmm::BUMP_MATRIX as usize + s] = [
            f(st[tss::BUMPENVMAT00]),
            f(st[tss::BUMPENVMAT01]),
            f(st[tss::BUMPENVMAT10]),
            f(st[tss::BUMPENVMAT11]),
        ];
        out[ps_vmm::BUMP_LUMINANCE as usize + s] = [
            f(st[tss::BUMPENVLSCALE]),
            f(st[tss::BUMPENVLOFFSET]),
            0.0,
            0.0,
        ];
    }
}

/// The fixed-function vertex shader for `key` (DXBC SM5 container).
pub fn vs(key: &FfVsKey) -> Vec<u8> {
    vs::generate(key)
}

/// The fixed-function pixel shader for `key` (DXBC SM5 container).
pub fn ps(key: &FfPsKey) -> Vec<u8> {
    ps::generate(key)
}
