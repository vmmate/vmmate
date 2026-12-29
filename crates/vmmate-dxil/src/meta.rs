//! DXIL metadata: shader model, entry point, signatures, resources, and shader properties
//! (DirectXShaderCompiler docs/DXIL.rst, "Entry points", "Shader Properties and
//! Capabilities", "Signature element record", "Shader Resources").

use crate::Error;
use crate::container::ShaderKind;
use crate::ir::{Const, Md, MdId, Module, Type, ValueKind};

fn err(m: impl Into<String>) -> Error {
    Error::Malformed(m.into())
}

/// `DXIL::ComponentType`.
pub mod comp {
    pub const I1: u32 = 1;
    pub const I16: u32 = 2;
    pub const U16: u32 = 3;
    pub const I32: u32 = 4;
    pub const U32: u32 = 5;
    pub const I64: u32 = 6;
    pub const U64: u32 = 7;
    pub const F16: u32 = 8;
    pub const F32: u32 = 9;
    pub const F64: u32 = 10;
    pub const SNORM_F16: u32 = 11;
    pub const UNORM_F16: u32 = 12;
    pub const SNORM_F32: u32 = 13;
    pub const UNORM_F32: u32 = 14;
    pub const SNORM_F64: u32 = 15;
    pub const UNORM_F64: u32 = 16;
    pub const PACKED_S8X32: u32 = 17;
    pub const PACKED_U8X32: u32 = 18;
}

/// `DXIL::SemanticKind`.
pub mod sem {
    pub const ARBITRARY: u32 = 0;
    pub const VERTEX_ID: u32 = 1;
    pub const INSTANCE_ID: u32 = 2;
    pub const POSITION: u32 = 3;
    pub const RT_ARRAY_INDEX: u32 = 4;
    pub const VIEWPORT_ARRAY_INDEX: u32 = 5;
    pub const CLIP_DISTANCE: u32 = 6;
    pub const CULL_DISTANCE: u32 = 7;
    pub const OUTPUT_CONTROL_POINT_ID: u32 = 8;
    pub const DOMAIN_LOCATION: u32 = 9;
    pub const PRIMITIVE_ID: u32 = 10;
    pub const GS_INSTANCE_ID: u32 = 11;
    pub const SAMPLE_INDEX: u32 = 12;
    pub const IS_FRONT_FACE: u32 = 13;
    pub const COVERAGE: u32 = 14;
    pub const INNER_COVERAGE: u32 = 15;
    pub const TARGET: u32 = 16;
    pub const DEPTH: u32 = 17;
    pub const DEPTH_LESS_EQUAL: u32 = 18;
    pub const DEPTH_GREATER_EQUAL: u32 = 19;
    pub const STENCIL_REF: u32 = 20;
    pub const DISPATCH_THREAD_ID: u32 = 21;
    pub const GROUP_ID: u32 = 22;
    pub const GROUP_INDEX: u32 = 23;
    pub const GROUP_THREAD_ID: u32 = 24;
    pub const TESS_FACTOR: u32 = 25;
    pub const INSIDE_TESS_FACTOR: u32 = 26;
    pub const VIEW_ID: u32 = 27;
    pub const BARYCENTRICS: u32 = 28;
    pub const SHADING_RATE: u32 = 29;
    pub const CULL_PRIMITIVE: u32 = 30;
}

/// `DXIL::InterpolationMode`.
pub mod interp {
    pub const UNDEFINED: u32 = 0;
    pub const CONSTANT: u32 = 1;
    pub const LINEAR: u32 = 2;
    pub const LINEAR_CENTROID: u32 = 3;
    pub const NOPERSPECTIVE: u32 = 4;
    pub const NOPERSPECTIVE_CENTROID: u32 = 5;
    pub const LINEAR_SAMPLE: u32 = 6;
    pub const NOPERSPECTIVE_SAMPLE: u32 = 7;
}

/// `DXIL::ResourceKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResKind {
    Texture1D,
    Texture2D,
    Texture2DMS,
    Texture3D,
    TextureCube,
    Texture1DArray,
    Texture2DArray,
    Texture2DMSArray,
    TextureCubeArray,
    TypedBuffer,
    RawBuffer,
    StructuredBuffer,
    CBuffer,
    Sampler,
    TBuffer,
    RtAccelerationStructure,
    FeedbackTexture2D,
    FeedbackTexture2DArray,
}

impl ResKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::Texture1D,
            2 => Self::Texture2D,
            3 => Self::Texture2DMS,
            4 => Self::Texture3D,
            5 => Self::TextureCube,
            6 => Self::Texture1DArray,
            7 => Self::Texture2DArray,
            8 => Self::Texture2DMSArray,
            9 => Self::TextureCubeArray,
            10 => Self::TypedBuffer,
            11 => Self::RawBuffer,
            12 => Self::StructuredBuffer,
            13 => Self::CBuffer,
            14 => Self::Sampler,
            15 => Self::TBuffer,
            16 => Self::RtAccelerationStructure,
            17 => Self::FeedbackTexture2D,
            18 => Self::FeedbackTexture2DArray,
            _ => return None,
        })
    }

    pub fn is_texture(self) -> bool {
        matches!(
            self,
            Self::Texture1D
                | Self::Texture2D
                | Self::Texture2DMS
                | Self::Texture3D
                | Self::TextureCube
                | Self::Texture1DArray
                | Self::Texture2DArray
                | Self::Texture2DMSArray
                | Self::TextureCubeArray
        )
    }

    pub fn is_buffer(self) -> bool {
        matches!(
            self,
            Self::TypedBuffer | Self::RawBuffer | Self::StructuredBuffer | Self::TBuffer
        )
    }
}

/// `DXIL::ResourceClass` (defined in vmmate-dxbc, shared with the root layout types).
pub use vmmate_dxbc::msl::root::ResClass;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigElement {
    /// The element ID loadInput / storeOutput use.
    pub id: u32,
    pub name: String,
    pub comp: u32,
    pub kind: u32,
    pub indices: Vec<u32>,
    pub interp: u32,
    pub rows: u32,
    pub cols: u32,
    /// -1 when the element is not packed (system values read by intrinsics).
    pub start_row: i32,
    pub start_col: i32,
    /// GS output stream.
    pub stream: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub class: ResClass,
    /// The range ID createHandle names.
    pub id: u32,
    pub name: String,
    pub space: u32,
    pub lower: u32,
    /// Range size (u32::MAX = unbounded).
    pub size: u32,
    pub kind: ResKind,
    /// Element component type of typed resources (`comp::*`; 0 if none).
    pub comp: u32,
    /// Structured buffer stride in bytes.
    pub stride: u32,
    pub sample_count: u32,
    pub globally_coherent: bool,
    pub has_counter: bool,
    pub rov: bool,
    /// CBV size in bytes.
    pub cb_size: u32,
    /// Sampler kind: 0 default, 1 comparison, 2 mono.
    pub sampler_kind: u32,
    /// The Atomic64Use tag (3): 64-bit atomics on this typed resource (SM 6.6).
    pub atomic64: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Resources {
    pub srvs: Vec<Resource>,
    pub uavs: Vec<Resource>,
    pub cbvs: Vec<Resource>,
    pub samplers: Vec<Resource>,
}

/// Undoes the `ulong` widening of SM 6.6 64-bit typed UAV textures (Atomic64Use tag) for a
/// GPU without ulong texture atomics (M1) or where they are off (the default caps mode):
/// they go back to the 32-bit `uint` / `int` pair declaration that compiles everywhere
/// (loads and stores keep working; their 64-bit atomics are then refused).
pub fn narrow_atomic64(res: &mut Resources) {
    for r in res
        .uavs
        .iter_mut()
        .filter(|r| r.atomic64 && r.kind.is_texture())
    {
        r.comp = match r.comp {
            comp::I64 => comp::I32,
            comp::U64 => comp::U32,
            c => c,
        };
    }
}

impl Resources {
    pub fn list(&self, c: ResClass) -> &[Resource] {
        match c {
            ResClass::Srv => &self.srvs,
            ResClass::Uav => &self.uavs,
            ResClass::Cbv => &self.cbvs,
            ResClass::Sampler => &self.samplers,
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Resource> {
        self.srvs
            .iter()
            .chain(&self.uavs)
            .chain(&self.cbvs)
            .chain(&self.samplers)
    }
}

/// The shader's entry point and properties.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShaderInfo {
    /// Index into `Module::functions`.
    pub function: usize,
    pub name: String,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    pub patch_constants: Vec<SigElement>,
    pub resources: Resources,
    pub flags: u64,
    pub num_threads: [u32; 3],
    /// `[WaveSize(N)]` (tag 11, SM 6.6): the lane count the shader was written for; SM 6.8's
    /// `[WaveSize(min, max, preferred)]` (tag 23) as (min, max). The translator runs 32 lanes.
    pub wave_size: Option<u32>,
    pub wave_size_range: Option<(u32, u32)>,
    /// Raw state lists for GS / DS / HS / MS / AS (tag, values).
    pub stage_state: Vec<(u32, Vec<i64>)>,
    /// Mesh shader state (tag 9).
    pub mesh: Option<MeshState>,
    /// Hull shaders: the patch constant function (index into `Module::functions`; tag 3's
    /// first value, a function reference the integer list above records as 0).
    pub patch_constant_function: Option<usize>,
    /// Hull shaders: `[maxtessfactor]` (tag 3's value 6, a float the integer list above
    /// truncates).
    pub hs_max_factor: Option<f32>,
    /// Amplification shader payload size in bytes (tag 10).
    pub amp_payload_bytes: Option<u32>,
    pub sm_major: u32,
    pub sm_minor: u32,
    pub dxil_major: u32,
    pub dxil_minor: u32,
}

/// `kDxilGSStateTag` (tag 1): a geometry shader's declarations, checked against D3D's limits
/// before anything is sized from them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GsState {
    /// `DXIL::InputPrimitive`: 1 point, 2 line, 3 triangle, 6 line with adjacency, 7 triangle
    /// with adjacency, 8.. patches.
    pub input: u32,
    /// `[maxvertexcount]`, 1..=1024.
    pub max_vertices: u32,
    /// Bit n: stream n has outputs.
    pub stream_mask: u32,
    /// `DXIL::PrimitiveTopology`: 1 point list, 3 line strip, 5 triangle strip.
    pub topology: u32,
    /// `[instance]`, 1..=32.
    pub instances: u32,
}

impl GsState {
    /// Vertices per input primitive: 1, 2, 3, 4 (lines with adjacency), 6 (triangles with
    /// adjacency) or a patch's 1..=32 control points (`DXIL::InputPrimitive` 8..=39); None
    /// for any other value.
    pub fn input_vertices(&self) -> Option<u32> {
        match self.input {
            1 => Some(1),
            2 => Some(2),
            3 => Some(3),
            6 => Some(4),
            7 => Some(6),
            p @ 8..=39 => p.checked_sub(7),
            _ => None,
        }
    }
}

/// D3D's geometry shader limits (D3D11_GS_MAX_OUTPUT_VERTEX_COUNT_ACROSS_INSTANCES,
/// D3D11_GS_MAX_INSTANCE_COUNT).
pub const GS_MAX_VERTICES: u32 = 1024;
pub const GS_MAX_INSTANCES: u32 = 32;

impl ShaderInfo {
    /// The geometry shader state (tag 1), or None without one or with values outside D3D's
    /// limits (a malformed or hostile container).
    pub fn gs_state(&self) -> Option<GsState> {
        let v = &self.stage_state.iter().find(|(t, _)| *t == 1)?.1;
        let at = |i: usize| v.get(i).and_then(|&x| u32::try_from(x).ok());
        let s = GsState {
            input: at(0)?,
            max_vertices: at(1)?,
            stream_mask: at(2)?,
            topology: at(3)?,
            instances: at(4).unwrap_or(1).max(1),
        };
        ((1..=GS_MAX_VERTICES).contains(&s.max_vertices)
            && s.input_vertices().is_some()
            && s.instances <= GS_MAX_INSTANCES
            && s.stream_mask <= 0xf
            && matches!(s.topology, 1 | 3 | 5))
        .then_some(s)
    }
}

/// Tessellator domain (`DXIL::TessellatorDomain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TessDomain {
    Isoline,
    Tri,
    Quad,
}

impl TessDomain {
    fn from_dxil(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Isoline),
            2 => Some(Self::Tri),
            3 => Some(Self::Quad),
            _ => None,
        }
    }
    /// SV_TessFactor / SV_InsideTessFactor component counts.
    pub fn factor_counts(self) -> (u32, u32) {
        match self {
            Self::Isoline => (2, 0),
            Self::Tri => (3, 1),
            Self::Quad => (4, 2),
        }
    }
}

/// `kDxilHSStateTag` (tag 3): a hull shader's declarations, checked against D3D's limits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HsState {
    /// Input / output control points per patch, 1..=32 (output may be 0: no control points).
    pub input_cps: u32,
    pub output_cps: u32,
    pub domain: TessDomain,
    /// `DXIL::TessellatorPartitioning`: 1 integer, 2 pow2, 3 fractional odd, 4 fractional even.
    pub partitioning: u32,
    /// `DXIL::TessellatorOutputPrimitive`: 1 point, 2 line, 3 triangle cw, 4 triangle ccw.
    pub output: u32,
    /// `[maxtessfactor]`, 1..=64.
    pub max_factor: f32,
}

/// `kDxilDSStateTag` (tag 2): a domain shader's domain and control points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DsState {
    pub domain: TessDomain,
    pub input_cps: u32,
}

impl ShaderInfo {
    /// The hull shader state, or None without one or with values outside D3D's limits.
    pub fn hs_state(&self) -> Option<HsState> {
        let v = &self.stage_state.iter().find(|(t, _)| *t == 3)?.1;
        let at = |i: usize| v.get(i).and_then(|&x| u32::try_from(x).ok());
        let s = HsState {
            input_cps: at(1)?,
            output_cps: at(2)?,
            domain: TessDomain::from_dxil(at(3)?)?,
            partitioning: at(4)?,
            output: at(5)?,
            // [maxtessfactor] is a float (the integer list truncates it)
            max_factor: self
                .hs_max_factor
                .unwrap_or_else(|| v.get(6).map_or(64.0, |&x| x as f32)),
        };
        ((1..=32).contains(&s.input_cps)
            && s.output_cps <= 32
            && (1..=4).contains(&s.partitioning)
            && (1..=4).contains(&s.output)
            && self.patch_constant_function.is_some())
        .then(|| HsState {
            max_factor: if (1.0..=64.0).contains(&s.max_factor) {
                s.max_factor
            } else {
                64.0
            },
            ..s
        })
    }

    /// The domain shader state, or None without one or with values outside D3D's limits.
    pub fn ds_state(&self) -> Option<DsState> {
        let v = &self.stage_state.iter().find(|(t, _)| *t == 2)?.1;
        let at = |i: usize| v.get(i).and_then(|&x| u32::try_from(x).ok());
        let s = DsState {
            domain: TessDomain::from_dxil(at(0)?)?,
            input_cps: at(1)?,
        };
        (s.input_cps <= 32).then_some(s)
    }
}

/// `kDxilMSStateTag`: output limits and topology of a mesh shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeshState {
    pub max_vertices: u32,
    pub max_primitives: u32,
    /// `DXIL::MeshOutputTopology`: 1 line, 2 triangle.
    pub topology: u32,
    pub payload_bytes: u32,
}

/// Shader flag bits (`ShaderFlags` tag 0).
pub mod flags {
    pub const DOUBLES: u64 = 1 << 2;
    pub const EARLY_DEPTH_STENCIL: u64 = 1 << 3;
    pub const LOW_PRECISION: u64 = 1 << 5;
    pub const WAVE_OPS: u64 = 1 << 19;
    pub const INT64: u64 = 1 << 20;
    pub const NATIVE_LOW_PRECISION: u64 = 1 << 23;
    pub const RES_HEAP: u64 = 1 << 30;
    pub const SAMPLER_HEAP: u64 = 1 << 31;
}

pub struct MdReader<'a> {
    pub m: &'a Module,
}

impl<'a> MdReader<'a> {
    pub fn node(&self, id: MdId) -> Option<&'a [Option<MdId>]> {
        match self.m.md(id)? {
            Md::Node { ops, .. } => Some(ops),
            _ => None,
        }
    }

    pub fn op(&self, id: MdId, i: usize) -> Option<MdId> {
        self.node(id)?.get(i).copied().flatten()
    }

    pub fn string(&self, id: MdId) -> Option<String> {
        match self.m.md(id)? {
            Md::String(s) => Some(String::from_utf8_lossy(s).into_owned()),
            _ => None,
        }
    }

    pub fn int(&self, id: MdId) -> Option<i64> {
        match self.m.md(id)? {
            Md::Value { val, .. } => match &self.m.values.get(*val as usize)?.kind {
                ValueKind::Const(Const::Int(v)) => Some(*v),
                ValueKind::Const(Const::Null) => Some(0),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn float(&self, id: MdId) -> Option<f64> {
        match self.m.md(id)? {
            Md::Value { val, ty } => {
                match (&self.m.values.get(*val as usize)?.kind, self.m.ty(*ty)) {
                    (ValueKind::Const(Const::Float(b)), Type::Float) => {
                        Some(f64::from(f32::from_bits(*b as u32)))
                    }
                    (ValueKind::Const(Const::Float(b)), Type::Double) => Some(f64::from_bits(*b)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The function a metadata value refers to.
    pub fn function(&self, id: MdId) -> Option<usize> {
        match self.m.md(id)? {
            Md::Value { val, .. } => match &self.m.values.get(*val as usize)?.kind {
                ValueKind::Function(f) => Some(*f),
                _ => None,
            },
            _ => None,
        }
    }

    fn int_at(&self, node: MdId, i: usize) -> Option<i64> {
        self.int(self.op(node, i)?)
    }

    fn u32_at(&self, node: MdId, i: usize) -> Result<u32, Error> {
        let v = self
            .int_at(node, i)
            .ok_or_else(|| err(format!("metadata field {i} is not an integer")))?;
        Ok(v as u32)
    }
}

/// Signature registers per element (D3D12: 32 input/output registers; patch constants too).
pub const MAX_SIG_ROWS: u32 = 32;

fn parse_sig(r: &MdReader, list: Option<MdId>) -> Result<Vec<SigElement>, Error> {
    let Some(list) = list else {
        return Ok(Vec::new());
    };
    let ops = r.node(list).ok_or_else(|| err("signature list"))?;
    let mut out = Vec::with_capacity(ops.len());
    for e in ops.iter() {
        let e = e.ok_or_else(|| err("null signature element"))?;
        let indices = match r.op(e, 4) {
            Some(n) => r
                .node(n)
                .ok_or_else(|| err("semantic index list"))?
                .iter()
                .map(|x| {
                    x.and_then(|x| r.int(x))
                        .map(|v| v as u32)
                        .ok_or_else(|| err("semantic index"))
                })
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        };
        let mut stream = 0;
        if let Some(ext) = r.op(e, 10)
            && let Some(kv) = r.node(ext)
        {
            for pair in kv.chunks(2) {
                if let [Some(k), Some(v)] = pair
                    && r.int(*k) == Some(0)
                {
                    stream = r.int(*v).unwrap_or(0) as u32;
                }
            }
        }
        let el = SigElement {
            id: r.u32_at(e, 0)?,
            name: r.op(e, 1).and_then(|s| r.string(s)).unwrap_or_default(),
            comp: r.u32_at(e, 2)?,
            kind: r.u32_at(e, 3)?,
            indices,
            interp: r.u32_at(e, 5)?,
            rows: r.u32_at(e, 6)?,
            cols: r.u32_at(e, 7)?,
            start_row: r.int_at(e, 8).unwrap_or(-1) as i32,
            start_col: r.int_at(e, 9).unwrap_or(-1) as i32,
            stream,
        };
        // D3D12 limits: 32 rows of 4 components (signature registers), 4 streams
        if el.rows == 0
            || el.rows > MAX_SIG_ROWS
            || el.cols == 0
            || el.cols > 4
            || el.start_row >= MAX_SIG_ROWS as i32
            || el.start_col > 3
            || el.stream > 3
            || el.name.len() > 256
        {
            return Err(err(format!("signature element {} out of range", el.id)));
        }
        out.push(el);
        if out.len() > 4096 {
            return Err(err("signature too large"));
        }
    }
    Ok(out)
}

fn tag_values(r: &MdReader, list: Option<MdId>) -> Vec<(u32, MdId)> {
    let mut out = Vec::new();
    if let Some(l) = list
        && let Some(ops) = r.node(l)
    {
        for pair in ops.chunks(2) {
            if let [Some(k), Some(v)] = pair
                && let Some(k) = r.int(*k)
            {
                out.push((k as u32, *v));
            }
        }
    }
    out
}

fn parse_resources(r: &MdReader, list: Option<MdId>) -> Result<Resources, Error> {
    let mut res = Resources::default();
    let Some(list) = list else {
        return Ok(res);
    };
    for (ci, class) in [
        ResClass::Srv,
        ResClass::Uav,
        ResClass::Cbv,
        ResClass::Sampler,
    ]
    .into_iter()
    .enumerate()
    {
        let Some(l) = r.op(list, ci) else { continue };
        let ops = r.node(l).ok_or_else(|| err("resource list"))?;
        for rec in ops.iter() {
            let rec = rec.ok_or_else(|| err("null resource record"))?;
            let mut x = Resource {
                class,
                id: r.u32_at(rec, 0)?,
                name: r.op(rec, 2).and_then(|s| r.string(s)).unwrap_or_default(),
                space: r.u32_at(rec, 3)?,
                lower: r.u32_at(rec, 4)?,
                size: r.u32_at(rec, 5)?,
                kind: ResKind::CBuffer,
                comp: 0,
                stride: 0,
                sample_count: 0,
                globally_coherent: false,
                has_counter: false,
                rov: false,
                cb_size: 0,
                sampler_kind: 0,
                atomic64: false,
            };
            let ext = match class {
                ResClass::Srv => {
                    x.kind =
                        ResKind::from_u32(r.u32_at(rec, 6)?).ok_or_else(|| err("SRV shape"))?;
                    x.sample_count = r.int_at(rec, 7).unwrap_or(0) as u32;
                    r.op(rec, 8)
                }
                ResClass::Uav => {
                    x.kind =
                        ResKind::from_u32(r.u32_at(rec, 6)?).ok_or_else(|| err("UAV shape"))?;
                    x.globally_coherent = r.int_at(rec, 7).unwrap_or(0) != 0;
                    x.has_counter = r.int_at(rec, 8).unwrap_or(0) != 0;
                    x.rov = r.int_at(rec, 9).unwrap_or(0) != 0;
                    r.op(rec, 10)
                }
                ResClass::Cbv => {
                    x.kind = ResKind::CBuffer;
                    x.cb_size = r.int_at(rec, 6).unwrap_or(0) as u32;
                    r.op(rec, 7)
                }
                ResClass::Sampler => {
                    x.kind = ResKind::Sampler;
                    x.sampler_kind = r.int_at(rec, 6).unwrap_or(0) as u32;
                    r.op(rec, 7)
                }
            };
            for (k, v) in tag_values(r, ext) {
                match k {
                    0 => x.comp = r.int(v).unwrap_or(0) as u32,
                    1 => x.stride = r.int(v).unwrap_or(0) as u32,
                    // kDxilAtomic64UseTag: a 64-bit typed resource with 64-bit atomics
                    3 => x.atomic64 = r.int(v).unwrap_or(0) != 0,
                    _ => {}
                }
            }
            // SM 6.6 64-bit typed textures (`RWTexture2D<uint64_t>` over R32G32_UINT) arrive as
            // U32 / I32 with the Atomic64Use tag; they are declared `ulong` (Metal's ulong
            // texture atomics), which `comp::U64` marks (docs/designs/b3-dx12-ue5.md §11.2)
            if x.atomic64 && class == ResClass::Uav && x.kind.is_texture() {
                x.comp = match x.comp {
                    comp::I32 => comp::I64,
                    comp::U32 => comp::U64,
                    c => c,
                };
            }
            match class {
                ResClass::Srv => res.srvs.push(x),
                ResClass::Uav => res.uavs.push(x),
                ResClass::Cbv => res.cbvs.push(x),
                ResClass::Sampler => res.samplers.push(x),
            }
            if res.all().count() > 1 << 16 {
                return Err(err("too many resources"));
            }
        }
    }
    Ok(res)
}

/// Read the shader's metadata (the one entry point of a non-library shader).
pub fn shader_info(m: &Module, kind: ShaderKind) -> Result<ShaderInfo, Error> {
    let r = MdReader { m };
    let mut info = ShaderInfo::default();
    if let Some(sm) = m
        .named_md("dx.shaderModel")
        .and_then(|v| v.first().copied())
    {
        info.sm_major = r.int_at(sm, 1).unwrap_or(0) as u32;
        info.sm_minor = r.int_at(sm, 2).unwrap_or(0) as u32;
    }
    if let Some(v) = m.named_md("dx.version").and_then(|v| v.first().copied()) {
        info.dxil_major = r.int_at(v, 0).unwrap_or(1) as u32;
        info.dxil_minor = r.int_at(v, 1).unwrap_or(0) as u32;
    }
    let eps = m
        .named_md("dx.entryPoints")
        .ok_or_else(|| err("no dx.entryPoints"))?;
    if kind != ShaderKind::Library && eps.len() != 1 {
        return Err(err(format!("{} entry points", eps.len())));
    }
    let ep = *eps.first().ok_or_else(|| err("no entry point"))?;
    info.function = r
        .op(ep, 0)
        .and_then(|f| r.function(f))
        .ok_or_else(|| err("entry point function"))?;
    info.name = r.op(ep, 1).and_then(|s| r.string(s)).unwrap_or_default();
    if let Some(sigs) = r.op(ep, 2) {
        info.inputs = parse_sig(&r, r.op(sigs, 0))?;
        info.outputs = parse_sig(&r, r.op(sigs, 1))?;
        info.patch_constants = parse_sig(&r, r.op(sigs, 2))?;
    }
    let res_list = r
        .op(ep, 3)
        .or_else(|| m.named_md("dx.resources").and_then(|v| v.first().copied()));
    info.resources = parse_resources(&r, res_list)?;
    for (tag, v) in tag_values(&r, r.op(ep, 4)) {
        match tag {
            0 => info.flags = r.int(v).unwrap_or(0) as u64,
            4 => {
                for (i, n) in info.num_threads.iter_mut().enumerate() {
                    *n = r.int_at(v, i).unwrap_or(1) as u32;
                }
            }
            11 => info.wave_size = r.int_at(v, 0).map(|x| x as u32),
            23 => {
                info.wave_size_range = Some((
                    r.int_at(v, 0).unwrap_or(0) as u32,
                    r.int_at(v, 1).unwrap_or(0) as u32,
                ));
            }
            9 | 10 => {
                // (numthreads node, ...)
                if let Some(nt) = r.op(v, 0) {
                    for (i, n) in info.num_threads.iter_mut().enumerate() {
                        *n = r.int_at(nt, i).unwrap_or(1) as u32;
                    }
                }
                if tag == 9 {
                    info.mesh = Some(MeshState {
                        max_vertices: r.int_at(v, 1).unwrap_or(0) as u32,
                        max_primitives: r.int_at(v, 2).unwrap_or(0) as u32,
                        topology: r.int_at(v, 3).unwrap_or(0) as u32,
                        payload_bytes: r.int_at(v, 4).unwrap_or(0) as u32,
                    });
                } else {
                    info.amp_payload_bytes = Some(r.int_at(v, 1).unwrap_or(0) as u32);
                }
            }
            1..=3 => {
                if tag == 3 {
                    info.patch_constant_function = r.op(v, 0).and_then(|f| r.function(f));
                    info.hs_max_factor = r
                        .op(v, 6)
                        .and_then(|o| r.float(o))
                        .map(|f| f as f32)
                        .filter(|f| f.is_finite());
                }
                let vals = r
                    .node(v)
                    .map(|ops| {
                        ops.iter()
                            .map(|o| {
                                o.and_then(|o| r.int(o).or_else(|| r.float(o).map(|f| f as i64)))
                                    .unwrap_or(0)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                info.stage_state.push((tag, vals));
            }
            _ => {}
        }
    }
    Ok(info)
}
