//! D3DReflect's model: one parse of a DXBC container (RDEF, ISGN/OSGN/PCSG and their SM5.1
//! forms, SHDR/SHEX, STAT, SFI0) into the objects ID3D11ShaderReflection and
//! ID3D12ShaderReflection hand out. The constant-buffer, variable and type nodes are themselves
//! the COM objects (vtable pointer first, [`com`]); they live as long as the reflection object.
//!
//! Format references: Microsoft's d3d11shader.h / d3d12shader.h structures (what each field
//! means), d3d11TokenizedProgramFormat.hpp (SHEX tokens) and the public DXBC chunk write-ups
//! (RDEF, STAT); Windows' answers as Wine's reflection.c states them.

pub mod com;
#[cfg(test)]
mod tests;

use crate::container::{self, Chunk, u32_at};
use std::ffi::CString;

/// Program types (the high half of the version token and of RDEF's target).
pub const PIXEL: u32 = 0;
pub const VERTEX: u32 = 1;
pub const GEOMETRY: u32 = 2;
pub const HULL: u32 = 3;
pub const DOMAIN: u32 = 4;
pub const COMPUTE: u32 = 5;

/// STAT words (u32 each, 29 in SM4, 37 in SM5) by index.
pub mod stat {
    pub const INSTRUCTIONS: usize = 0;
    pub const TEMP_REGISTERS: usize = 1;
    pub const DEFS: usize = 2;
    pub const DCLS: usize = 3;
    pub const FLOAT: usize = 4;
    pub const INT: usize = 5;
    pub const UINT: usize = 6;
    pub const STATIC_FLOW: usize = 7;
    pub const DYNAMIC_FLOW: usize = 8;
    pub const MACRO: usize = 9;
    pub const TEMP_ARRAYS: usize = 10;
    pub const ARRAY: usize = 11;
    pub const CUT: usize = 12;
    pub const EMIT: usize = 13;
    pub const TEXTURE_NORMAL: usize = 14;
    pub const TEXTURE_LOAD: usize = 15;
    pub const TEXTURE_COMP: usize = 16;
    pub const TEXTURE_BIAS: usize = 17;
    pub const TEXTURE_GRADIENT: usize = 18;
    pub const MOV: usize = 19;
    pub const MOVC: usize = 20;
    pub const CONVERSION: usize = 21;
    pub const BITWISE: usize = 22;
    pub const GS_INPUT_PRIMITIVE: usize = 23;
    pub const GS_OUTPUT_TOPOLOGY: usize = 24;
    pub const GS_MAX_OUTPUT_VERTICES: usize = 25;
    pub const SAMPLE_FREQUENCY: usize = 28;
    pub const GS_INSTANCES: usize = 29;
    pub const CONTROL_POINTS: usize = 30;
    pub const HS_OUTPUT_PRIMITIVE: usize = 31;
    pub const HS_PARTITIONING: usize = 32;
    pub const TESSELLATOR_DOMAIN: usize = 33;
    pub const BARRIERS: usize = 34;
    pub const INTERLOCKED: usize = 35;
    pub const TEXTURE_STORES: usize = 36;
    pub const WORDS: usize = 37;
}

/// D3D_SHADER_VARIABLE_CLASS values used here.
pub const SVC_INTERFACE_POINTER: u16 = 7;
/// D3D_SHADER_VARIABLE_FLAGS: D3D_SVF_INTERFACE_POINTER.
pub const SVF_INTERFACE_POINTER: u32 = 4;
/// D3D_SHADER_REQUIRES_EARLY_DEPTH_STENCIL.
pub const REQUIRES_EARLY_DEPTH_STENCIL: u64 = 2;

/// Why D3DReflect fails (the HRESULT depends on the version, see `crate::api`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReflectError {
    /// Not a container, or a chunk that does not parse.
    Malformed,
    /// A shader model this d3dcompiler version does not reflect (SM5.1 before _47; DXIL).
    Unsupported,
}

/// One signature element (D3D11/D3D12_SIGNATURE_PARAMETER_DESC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigParam {
    pub name: CString,
    pub index: u32,
    pub register: u32,
    pub system_value: u32,
    pub component_type: u32,
    pub mask: u8,
    pub rw_mask: u8,
    pub stream: u32,
    pub min_precision: u32,
}

/// One bound resource (D3D12_SHADER_INPUT_BIND_DESC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub name: CString,
    pub ty: u32,
    pub bind_point: u32,
    pub bind_count: u32,
    pub flags: u32,
    pub return_type: u32,
    pub dimension: u32,
    pub samples: u32,
    pub space: u32,
    pub id: u32,
}

/// A type node (ID3D11ShaderReflectionType): one per variable and per struct member, so each
/// carries its own Offset.
#[repr(C)]
pub struct Type {
    vtbl: &'static com::TypeVtbl,
    pub class: u32,
    pub ty: u32,
    pub rows: u32,
    pub columns: u32,
    pub elements: u32,
    pub members: u32,
    pub offset: u32,
    pub name: Option<CString>,
    pub member_list: Vec<(CString, Box<Type>)>,
    pub subtype: Option<Box<Type>>,
    pub base: Option<Box<Type>>,
    pub interfaces: Vec<Box<Type>>,
}

/// A variable (ID3D11ShaderReflectionVariable).
#[repr(C)]
pub struct Variable {
    vtbl: &'static com::VariableVtbl,
    /// The owning buffer (set once the buffer is boxed; it outlives the variable).
    buffer: *const CBuffer,
    pub name: CString,
    pub start_offset: u32,
    pub size: u32,
    pub flags: u32,
    pub default: Option<Box<[u8]>>,
    pub start_texture: u32,
    pub texture_size: u32,
    pub start_sampler: u32,
    pub sampler_size: u32,
    pub ty: Box<Type>,
}

/// A constant buffer (ID3D11ShaderReflectionConstantBuffer).
#[repr(C)]
pub struct CBuffer {
    vtbl: &'static com::CBufferVtbl,
    pub name: CString,
    pub ty: u32,
    pub size: u32,
    pub flags: u32,
    pub vars: Vec<Box<Variable>>,
}

/// Everything D3DReflect reads from one container.
pub struct Model {
    /// The program's version token: type << 16 | major << 4 | minor.
    pub version: u32,
    pub creator: Option<CString>,
    pub flags: u32,
    pub cbuffers: Vec<Box<CBuffer>>,
    pub bindings: Vec<Binding>,
    pub inputs: Vec<SigParam>,
    pub outputs: Vec<SigParam>,
    pub patch_constants: Vec<SigParam>,
    pub stat: [u32; stat::WORDS],
    pub thread_group: [u32; 3],
    pub interface_slots: u32,
    pub requires: u64,
    pub min_feature_level: u32,
    /// RDEF lists bindings in the SM5.1 layout (register space, ID): d3dcompiler before _47
    /// refuses those, yet reflects an SM5.1 shader without bindings (reflection.c).
    pub sm51_bindings: bool,
}

impl Model {
    #[must_use]
    pub fn program_type(&self) -> u32 {
        self.version >> 16
    }

    /// (major, minor) of the shader model.
    #[must_use]
    pub fn shader_model(&self) -> (u32, u32) {
        ((self.version >> 4) & 0xf, self.version & 0xf)
    }
}

/// Bounds against crafted reflection data (far above what fxc emits): type nodes per container
/// (shared type offsets would otherwise expand exponentially), nesting depth, string length.
const MAX_TYPE_NODES: usize = 1 << 16;
const MAX_TYPE_DEPTH: u32 = 64;
const MAX_STRING: usize = 4096;
const MAX_RECORDS: usize = 1 << 16;

fn word(d: &[u8], off: usize) -> Result<u32, ReflectError> {
    u32_at(d, off).ok_or(ReflectError::Malformed)
}

/// Word `k` of the record at `base` (checked: offsets must not wrap on 32-bit).
fn field(d: &[u8], base: usize, k: usize) -> Result<u32, ReflectError> {
    word(d, at(base, k, 4)?)
}

fn at(base: usize, index: usize, stride: usize) -> Result<usize, ReflectError> {
    index
        .checked_mul(stride)
        .and_then(|o| o.checked_add(base))
        .ok_or(ReflectError::Malformed)
}

/// The NUL-terminated string at `off` in `d`.
fn string(d: &[u8], off: usize) -> Result<CString, ReflectError> {
    let tail = d.get(off..).ok_or(ReflectError::Malformed)?;
    let end = tail
        .iter()
        .take(MAX_STRING + 1)
        .position(|b| *b == 0)
        .ok_or(ReflectError::Malformed)?;
    CString::new(&tail[..end]).map_err(|_| ReflectError::Malformed)
}

/// Parses `bytes` (a whole container).
pub fn parse(bytes: &[u8]) -> Result<Model, ReflectError> {
    let chunks = container::parse(bytes).ok_or(ReflectError::Malformed)?;
    let program = container::find(&chunks, &[b"SHEX", b"SHDR"]);
    let rdef = container::find(&chunks, &[b"RDEF"]);
    if program.is_none() && container::find(&chunks, &[b"DXIL"]).is_some() {
        return Err(ReflectError::Unsupported);
    }
    let rdef_target = match rdef {
        Some(c) => word(c.data, 16)?,
        None => 0,
    };
    let version = match program {
        Some(p) => word(p.data, 0)?,
        None if rdef.is_some() => rdef_version(rdef_target),
        // a container with neither (an fx_4/fx_5 effect): an empty reflection, as Wine answers
        // (Windows' answer is not in its tests)
        None => 0,
    };
    let mut m = Model {
        version,
        creator: None,
        flags: 0,
        cbuffers: Vec::new(),
        bindings: Vec::new(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        patch_constants: Vec::new(),
        stat: [0; stat::WORDS],
        thread_group: [0; 3],
        interface_slots: 0,
        requires: 0,
        min_feature_level: 0,
        sm51_bindings: false,
    };
    if let Some(r) = rdef {
        parse_rdef(r.data, &mut m)?;
    }
    let ps = m.program_type() == PIXEL;
    let sig = |tags: &[(&[u8; 4], u32)], outputs: bool| -> Result<Vec<SigParam>, ReflectError> {
        for (tag, format) in tags {
            if let Some(c) = container::find(&chunks, &[*tag]) {
                return parse_signature(c.data, *format, ps && outputs);
            }
        }
        Ok(Vec::new())
    };
    m.inputs = sig(&[(b"ISG1", 1), (b"ISGN", 0)], false)?;
    m.outputs = sig(&[(b"OSG1", 1), (b"OSG5", 5), (b"OSGN", 0)], true)?;
    m.patch_constants = sig(&[(b"PSG1", 1), (b"PCSG", 0)], false)?;
    if let Some(s) = container::find(&chunks, &[b"STAT"]) {
        for (i, w) in m.stat.iter_mut().enumerate() {
            *w = u32_at(s.data, i * 4).unwrap_or(0);
        }
    }
    let mut early_depth = false;
    if let Some(p) = program {
        scan_program(p.data, &mut m.thread_group, &mut early_depth);
    }
    let features = container::find(&chunks, &[b"SFI0"])
        .and_then(|c| u32_at(c.data, 0))
        .unwrap_or(0);
    // D3D_SHADER_FEATURE_* and D3D_SHADER_REQUIRES_* share their bits, except feature 0x2
    // (raw/structured buffers on 4.x), whose bit means early depth-stencil among the requires
    m.requires = u64::from(features & !0x2)
        | if early_depth {
            REQUIRES_EARLY_DEPTH_STENCIL
        } else {
            0
        };
    m.min_feature_level = min_feature_level(&m, features, &chunks);
    Ok(m)
}

/// A version token from RDEF's target word (0xfffe0400 = vs_4_0).
fn rdef_version(target: u32) -> u32 {
    let ty = match target >> 16 {
        0xffff => PIXEL,
        0xfffe => VERTEX,
        0x4753 => GEOMETRY,
        0x4853 => HULL,
        0x4453 => DOMAIN,
        0x4353 => COMPUTE,
        _ => 0,
    };
    let major = (target >> 8) & 0xf;
    let minor = target & 0xf;
    (ty << 16) | (major << 4) | minor
}

fn min_feature_level(m: &Model, features: u32, chunks: &[Chunk<'_>]) -> u32 {
    if container::find(chunks, &[b"Aon9"]).is_some() {
        return 0x9100;
    }
    match m.shader_model() {
        (4, 0) => 0xa000,
        (4, _) => 0xa100,
        // 64 UAVs and UAVs at every stage need 11_1 hardware
        (5, _) if features & (0x4 | 0x8) != 0 => 0xb100,
        (5, _) => 0xb000,
        _ => 0xa000,
    }
}

/// The few SHEX/SHDR declarations reflection reports: dcl_thread_group and the global flags.
fn scan_program(p: &[u8], thread_group: &mut [u32; 3], early_depth: &mut bool) {
    const DCL_GLOBAL_FLAGS: u32 = 0x6a;
    const DCL_THREAD_GROUP: u32 = 0x9b;
    const CUSTOMDATA: u32 = 0x35;
    // word indices in u32 on every target, so the wrap check below is the same on 32-bit
    let Some(len) = u32_at(p, 4) else { return };
    let words = len.min(u32::try_from(p.len() / 4).unwrap_or(u32::MAX));
    let mut i: u32 = 2;
    let wd = |k: u32| u32_at(p, (k as usize).checked_mul(4)?);
    while i < words {
        let Some(tok) = wd(i) else { return };
        let op = tok & 0x7ff;
        let n = if op == CUSTOMDATA {
            i.checked_add(1).and_then(wd).unwrap_or(0)
        } else {
            (tok >> 24) & 0x7f
        };
        match op {
            DCL_THREAD_GROUP => {
                for (k, t) in (1u32..).zip(thread_group.iter_mut()) {
                    *t = i.checked_add(k).and_then(wd).unwrap_or(0);
                }
            }
            DCL_GLOBAL_FLAGS => *early_depth |= tok & (1 << 13) != 0,
            _ => {}
        }
        // checked: a CUSTOMDATA length near 2^32 must not wrap the index back
        match i.checked_add(n) {
            Some(j) if n != 0 => i = j,
            _ => return,
        }
    }
}

/// D3D_NAME of a pixel shader output: its signature names none for targets, depth and coverage,
/// Windows derives it from the semantic name (case-insensitive; reflection.c).
fn ps_output_name(name: &[u8], sysval: u32) -> u32 {
    let n = String::from_utf8_lossy(name).to_ascii_lowercase();
    match n.as_str() {
        "sv_target" => 64,
        "sv_depth" => 65,
        "sv_coverage" => 66,
        "sv_depthgreaterequal" => 67,
        "sv_depthlessequal" => 68,
        "sv_stencilref" => 69,
        _ => sysval,
    }
}

/// A signature chunk: format 0 (ISGN/OSGN/PCSG, 24-byte elements), 1 (ISG1/OSG1/PSG1, 32
/// bytes: stream first, min precision last) or 5 (OSG5, 28 bytes: stream first).
fn parse_signature(d: &[u8], format: u32, ps_outputs: bool) -> Result<Vec<SigParam>, ReflectError> {
    let count = word(d, 0)? as usize;
    if count > MAX_RECORDS {
        return Err(ReflectError::Malformed);
    }
    let base = word(d, 4)? as usize;
    let (stride, first) = match format {
        0 => (24, 0),
        1 => (32, 1),
        _ => (28, 1),
    };
    let mut out = Vec::with_capacity(count.min(d.len() / stride));
    for i in 0..count {
        let e = at(base, i, stride)?;
        let w = |k: usize| field(d, e, first + k);
        let name = string(d, w(0)? as usize)?;
        let masks = w(5)?;
        let mut system_value = w(2)?;
        if ps_outputs {
            system_value = ps_output_name(name.as_bytes(), system_value);
        }
        out.push(SigParam {
            index: w(1)?,
            system_value,
            component_type: w(3)?,
            register: w(4)?,
            mask: (masks & 0xff) as u8,
            rw_mask: ((masks >> 8) & 0xff) as u8,
            stream: if first == 1 { word(d, e)? } else { 0 },
            min_precision: if format == 1 { w(6)? } else { 0 },
            name,
        });
    }
    Ok(out)
}

/// Record sizes of an RDEF chunk.
struct Strides {
    cbuffer: usize,
    binding: usize,
    variable: usize,
    ty: usize,
    member: usize,
}

struct RdefReader<'a> {
    d: &'a [u8],
    s: Strides,
    nodes: usize,
}

fn parse_rdef(d: &[u8], m: &mut Model) -> Result<(), ReflectError> {
    let cb_count = word(d, 0)? as usize;
    let cb_off = word(d, 4)? as usize;
    let bind_count = word(d, 8)? as usize;
    let bind_off = word(d, 12)? as usize;
    let target = word(d, 16)?;
    m.flags = word(d, 20)?;
    let creator = word(d, 24)? as usize;
    if cb_count > MAX_RECORDS || bind_count > MAX_RECORDS {
        return Err(ReflectError::Malformed);
    }
    let major = (target >> 8) & 0xff;
    let mut s = Strides {
        cbuffer: 24,
        binding: 32,
        variable: 24,
        ty: 16,
        member: 12,
    };
    if major >= 5 {
        // RD11 header: magic, header size, cbuffer, binding, variable, type, member sizes,
        // interface slots ('RD11' for SM5.0, 0x25441313 for SM5.1 with register spaces)
        let magic = word(d, 28)?;
        if magic != 0x3131_4452 && magic != 0x2544_1313 {
            return Err(ReflectError::Malformed);
        }
        s = Strides {
            cbuffer: word(d, 36)? as usize,
            binding: word(d, 40)? as usize,
            variable: word(d, 44)? as usize,
            ty: word(d, 48)? as usize,
            member: word(d, 52)? as usize,
        };
        m.interface_slots = word(d, 56)?;
        if s.cbuffer < 24 || s.binding < 32 || s.variable < 24 || s.ty < 16 || s.member < 12 {
            return Err(ReflectError::Malformed);
        }
    }
    if creator != 0 {
        m.creator = Some(string(d, creator)?);
    }
    m.sm51_bindings = s.binding >= 40 && bind_count > 0;
    let mut r = RdefReader { d, s, nodes: 0 };
    for i in 0..bind_count {
        let b = at(bind_off, i, r.s.binding)?;
        let w = |k: usize| field(d, b, k);
        let point = w(5)?;
        let (space, id) = if r.s.binding >= 40 {
            (w(8)?, w(9)?)
        } else {
            (0, point)
        };
        m.bindings.push(Binding {
            name: string(d, w(0)? as usize)?,
            ty: w(1)?,
            return_type: w(2)?,
            dimension: w(3)?,
            samples: w(4)?,
            bind_point: point,
            bind_count: w(6)?,
            flags: w(7)?,
            space,
            id,
        });
    }
    for i in 0..cb_count {
        let c = at(cb_off, i, r.s.cbuffer)?;
        let w = |k: usize| field(d, c, k);
        let var_count = w(1)? as usize;
        let var_off = w(2)? as usize;
        if var_count > MAX_RECORDS {
            return Err(ReflectError::Malformed);
        }
        let mut vars = Vec::with_capacity(var_count.min(d.len() / 24));
        for v in 0..var_count {
            vars.push(r.variable(at(var_off, v, r.s.variable)?)?);
        }
        let mut cb = Box::new(CBuffer {
            vtbl: &com::CBUFFER_VTBL,
            name: string(d, w(0)? as usize)?,
            size: w(3)?,
            flags: w(4)?,
            ty: w(5)?,
            vars,
        });
        let cb_ptr: *const CBuffer = &*cb;
        for v in &mut cb.vars {
            v.buffer = cb_ptr;
        }
        m.cbuffers.push(cb);
    }
    Ok(())
}

impl RdefReader<'_> {
    fn variable(&mut self, v: usize) -> Result<Box<Variable>, ReflectError> {
        let d = self.d;
        let w = |k: usize| field(d, v, k);
        let size = w(2)?;
        let default_off = w(5)? as usize;
        let default = if default_off == 0 {
            None
        } else {
            let end = default_off
                .checked_add(size as usize)
                .ok_or(ReflectError::Malformed)?;
            Some(
                d.get(default_off..end)
                    .ok_or(ReflectError::Malformed)?
                    .into(),
            )
        };
        let sm5 = self.s.variable >= 40;
        Ok(Box::new(Variable {
            vtbl: &com::VARIABLE_VTBL,
            buffer: core::ptr::null(),
            name: string(d, w(0)? as usize)?,
            start_offset: w(1)?,
            size,
            flags: w(3)?,
            default,
            start_texture: if sm5 { w(6)? } else { u32::MAX },
            texture_size: if sm5 { w(7)? } else { 0 },
            start_sampler: if sm5 { w(8)? } else { u32::MAX },
            sampler_size: if sm5 { w(9)? } else { 0 },
            ty: self.ty(w(4)? as usize, 0, 0)?,
        }))
    }

    fn ty(&mut self, t: usize, offset: u32, depth: u32) -> Result<Box<Type>, ReflectError> {
        self.nodes += 1;
        if self.nodes > MAX_TYPE_NODES || depth > MAX_TYPE_DEPTH {
            return Err(ReflectError::Malformed);
        }
        let d = self.d;
        let w = |k: usize| field(d, t, k);
        let (cls_ty, rows_cols, elems_members) = (w(0)?, w(1)?, w(2)?);
        let member_off = w(3)? as usize;
        let class = cls_ty & 0xffff;
        let members = elems_members >> 16;
        let mut node = Box::new(Type {
            vtbl: &com::TYPE_VTBL,
            class,
            ty: cls_ty >> 16,
            rows: rows_cols & 0xffff,
            columns: rows_cols >> 16,
            elements: elems_members & 0xffff,
            // Windows reports one member for an interface pointer (reflection.c)
            members: if class == u32::from(SVC_INTERFACE_POINTER) {
                members.max(1)
            } else {
                members
            },
            offset,
            name: None,
            member_list: Vec::with_capacity((members as usize).min(d.len() / 12)),
            subtype: None,
            base: None,
            interfaces: Vec::new(),
        });
        for i in 0..members as usize {
            let mrec = at(member_off, i, self.s.member)?;
            let name = string(d, word(d, mrec)? as usize)?;
            let child = self.ty(field(d, mrec, 1)? as usize, field(d, mrec, 2)?, depth + 1)?;
            node.member_list.push((name, child));
        }
        if self.s.ty >= 36 {
            // SM5: subtype, base class, interface count and list, then the type's name
            let sub = w(4)? as usize;
            let base = w(5)? as usize;
            let iface_count = w(6)? as usize;
            let iface_off = w(7)? as usize;
            let name = w(8)? as usize;
            if sub != 0 && sub != t {
                node.subtype = Some(self.ty(sub, 0, depth + 1)?);
            }
            if base != 0 && base != t {
                node.base = Some(self.ty(base, 0, depth + 1)?);
            }
            if iface_count > MAX_RECORDS {
                return Err(ReflectError::Malformed);
            }
            for i in 0..iface_count {
                let off = word(d, at(iface_off, i, 4)?)? as usize;
                if off != t {
                    node.interfaces.push(self.ty(off, 0, depth + 1)?);
                }
            }
            if name != 0 {
                node.name = Some(string(d, name)?);
            }
        }
        Ok(node)
    }
}
