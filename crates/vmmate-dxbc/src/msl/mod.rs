//! DXBC (Shader Model 4/5) -> Metal Shading Language.
//!
//! Model: temps are `float4 r[N]` (DXBC registers are typeless; integer and bit ops
//! reinterpret with `as_type`), inputs/outputs are arrays `v[]` / `o[]` copied from/to
//! the stage structs. Vertex inputs bind by register (`[[attribute(n)]]`); stage-to-stage
//! values link by semantic (`[[user(texcoord0)]]`) like D3D, so VS and PS registers need
//! not match. Slots: vertex buffers buffer(0..15), constant buffers buffer(16 + n),
//! textures texture(n), samplers sampler(n).
//!
//! System values are entry parameters (never stage-in fields), so a shader without
//! user inputs has no `[[stage_in]]` at all. Pixel SV_Position is rebuilt as D3D sees it
//! (Metal's `[[position]].w` is 1/w). SM4/5 pixel outputs are identified by name
//! (SV_Target/SV_Depth/...; their signature system value is 0). Any system value without
//! an exact Metal equivalent is rejected with `TranslateError::Unsupported`.
//!
//! Compute shaders (cs_4_x/cs_5_0) become `kernel void cs_main`; the backend
//! dispatches with threadsPerThreadgroup = `Translated::threads_per_group`. UAV, raw /
//! structured buffer and TGSM binding rules are in the `memory` module docs.

pub mod bindidx;
pub mod gs;
mod io;
mod memory;
mod resource;
pub mod root;
mod rootbind;
pub mod tess;

pub use memory::{
    MAX_UAVS, UAV_BUFFER_SLOT_BASE, UAV_COUNTER_SLOT_BASE, UAV_SIZES_SLOT, UAV_TEXTURE_SLOT_BASE,
};

use io::{assemble, plan_io};
use memory::{SrvKind, Tgsm, UavKind};
use std::fmt::Write as _;

use crate::opcodes::reg;
use crate::program::{Index, Instruction, Operand, Select};
use crate::{Container, ShaderKind, SigElement, program_header};

pub const CBUFFER_SLOT_BASE: u32 = bindidx::CBUFFER_BASE;
/// D3D11 limits enforced on untrusted bytecode.
pub const MAX_CBUFFERS: u32 = bindidx::CBUFFERS;
pub const MAX_SAMPLERS: u32 = bindidx::MAX_SAMPLERS;
/// SRV slots t0..t127 (D3D11). Typed UAVs u# take texture(UAV_TEXTURE_SLOT_BASE + #)
/// (112-127): a shader that declares both t(112 + #) and a typed u# is refused; otherwise
/// the executor re-sends the high slots when the shader changes (vmmate-gpu bind.rs).
pub const MAX_TEXTURES: u32 = 128;
/// D3D11 compute limits.
pub const MAX_THREADS_PER_GROUP: u32 = 1024;
pub const MAX_TGSM_BYTES: u32 = 32768;
const MAX_IO_REGISTERS: u32 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateError {
    Container(String),
    Unsupported(String),
    Malformed(String),
}

impl std::fmt::Display for TranslateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for TranslateError {}

type Result<T> = std::result::Result<T, TranslateError>;

fn unsupported<T>(what: impl Into<String>) -> Result<T> {
    Err(TranslateError::Unsupported(what.into()))
}

/// Metal's vertex attribute limit (`[[attribute(0..30)]]`); D3D11 allows 32 input
/// elements, so a vertex shader consuming all 32 cannot be expressed.
pub const MAX_VERTEX_ATTRIBUTES: u32 = 31;

/// Register component type (D3D_REGISTER_COMPONENT_TYPE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ComponentType {
    Float,
    Uint,
    Sint,
}

/// One vertex shader input the input layout must feed.
///
/// Backend contract (CreateInputLayout / draw time): match each input to the layout
/// element with the same semantic name (case-insensitive) and index; a missing element
/// is an error (D3D fails CreateInputLayout). Bind it at `[[attribute(attribute)]]`
/// (NOT at `register`: D3D registers can be sparse and reach 31, Metal attributes are
/// compacted here in signature order). The MTLVertexFormat comes from the element's
/// DXGI format, not from the shader; Metal, like D3D, fills components the format lacks
/// with (0, 0, 0, 1), so a narrower format than `mask` is fine. The format's data class
/// must match `component`: float/unorm/snorm formats for `Float`, uint formats for
/// `Uint`, sint formats for `Sint` (Metal rejects a mismatch at pipeline creation; D3D
/// leaves it undefined). Every input must be bound, even if `used` is 0 (Metal requires a
/// vertex descriptor entry for every stage-in attribute).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VertexInput {
    pub semantic: String,
    pub semantic_index: u32,
    /// D3D input register (v#).
    pub register: u32,
    /// Metal `[[attribute(n)]]` index, < MAX_VERTEX_ATTRIBUTES.
    pub attribute: u32,
    /// Components declared by the signature (bit i = component i).
    pub mask: u8,
    /// Components the shader actually reads.
    pub used: u8,
    pub component: ComponentType,
}

/// A constant buffer the shader reads: D3D register cb#, at Metal `[[buffer(slot)]]`
/// (= CBUFFER_SLOT_BASE + register).
///
/// Backend contract: bind at least `vec4s * 16` bytes. Immediate-indexed reads up to
/// the declared size are not bounds-checked in the shader (only dynamically indexed
/// ones are), so a smaller app buffer must be padded (e.g. copied with setBytes /
/// a zero-filled scratch) rather than bound as is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConstantBufferBinding {
    pub register: u32,
    pub slot: u32,
    /// Declared size in float4 elements (4096 when dynamically indexed).
    pub vec4s: u32,
}

/// D3D shader resource view dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureKind {
    /// Typed buffer: Metal texture buffer (MTLTextureTypeTextureBuffer).
    Buffer,
    /// Bind as MTLTextureType2D with height 1 (Metal 1D textures have no mips).
    Texture1D,
    /// Bind as MTLTextureType2DArray with height 1.
    Texture1DArray,
    Texture2D,
    Texture2DArray,
    Texture2DMS,
    Texture2DMSArray,
    Texture3D,
    TextureCube,
    TextureCubeArray,
    /// ByteAddressBuffer: bind an R32Uint texture-buffer view (width = bytes / 4).
    RawBuffer,
    /// StructuredBuffer: R32Uint texture-buffer view; `stride` bytes per element.
    StructuredBuffer {
        stride: u32,
    },
}

/// How a translated shader accesses a typed UAV texture. Metal's read-write texture
/// tiers cover few formats (no bgra8Unorm, RG8/RG16/RG32 or RGB10A2), so a slot is
/// `access::read_write` only when the shader both reads (ld_uav_typed, atomics) and
/// writes it; store-only slots are `access::write`, load-only (or size-query-only) slots
/// `access::read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UavAccess {
    Read,
    Write,
    ReadWrite,
}

impl UavAccess {
    /// The MSL access qualifier.
    pub fn msl(self) -> &'static str {
        match self {
            UavAccess::Read => "access::read",
            UavAccess::Write => "access::write",
            UavAccess::ReadWrite => "access::read_write",
        }
    }

    pub(crate) fn of(reads: bool, writes: bool) -> Self {
        match (reads, writes) {
            (true, true) => UavAccess::ReadWrite,
            (false, true) => UavAccess::Write,
            _ => UavAccess::Read,
        }
    }
}

/// A UAV u#. Typed UAVs are textures at `[[texture(slot)]]` with `access`
/// (UAV_TEXTURE_SLOT_BASE + #); raw / structured UAVs are `device uint *` at
/// `[[buffer(slot)]]` (UAV_BUFFER_SLOT_BASE + #) whose byte size goes in the uint array
/// at `[[buffer(UAV_SIZES_SLOT)]]` (index #).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UavBinding {
    pub register: u32,
    pub slot: u32,
    /// Texture kind for typed UAVs (Buffer / Texture1D(Array) / Texture2D(Array) /
    /// Texture3D), RawBuffer or StructuredBuffer.
    pub kind: TextureKind,
    /// Typed UAV element type.
    pub component: ComponentType,
    /// Typed UAV texture access (ReadWrite for raw / structured UAVs, which are buffers).
    pub access: UavAccess,
}

/// A shader resource view the shader reads: t# at Metal `[[texture(slot)]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureBinding {
    pub register: u32,
    pub slot: u32,
    pub kind: TextureKind,
    /// Sampled with comparison somewhere: declared as a Metal depth texture, so the
    /// bound MTLTexture must have a depth pixel format.
    pub depth: bool,
    /// Return type of the view (float covers unorm/snorm).
    pub component: ComponentType,
}

/// A sampler s# at Metal `[[sampler(slot)]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplerBinding {
    pub register: u32,
    pub slot: u32,
    /// Declared as a comparison sampler (D3D10_SB_SAMPLER_MODE_COMPARISON): bind a
    /// MTLSamplerState with the D3D comparison function.
    pub comparison: bool,
}

/// Every resource binding the translated shader declares, so the executor binds
/// exactly these (no scanning of MSL text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShaderResources {
    pub constant_buffers: Vec<ConstantBufferBinding>,
    pub textures: Vec<TextureBinding>,
    pub samplers: Vec<SamplerBinding>,
    pub uavs: Vec<UavBinding>,
    /// Buffer index of the UAV byte-size array, when raw/structured UAVs are used or
    /// `loop_hits` is set.
    pub uav_sizes_slot: Option<u32>,
    /// A compute kernel whose loops report a spent loop budget: words
    /// [`LOOP_HITS_WORD`] and the next of the sizes array hold the GPU address of a 4-byte word
    /// the kernel adds 1 to (relaxed atomic) for each thread whose budget ran out. The address must
    /// be valid and the buffer resident whenever such a kernel runs.
    pub loop_hits: bool,
    /// Bit n = the shader updates the hidden append/consume counter of raw/structured
    /// UAV u n (n < 8): a `device atomic_uint *` at `[[buffer(UAV_COUNTER_SLOT_BASE + n)]]`.
    pub uav_counters: u8,
    /// (texture register, sampler register) of every sample, gather and lod instruction,
    /// sorted, each pair once: which samplers read which textures (the executor's A8 border
    /// remap, vmmate-gpu `a8border`). Sampler registers are declared ones (< 16).
    pub sample_pairs: Vec<(u32, u32)>,
    /// Raw / structured SRVs read as `device const uint *` (`MslOpt::SRVBUF`), not listed in
    /// `textures`: bind the view's buffer range at `[[buffer(slot)]]` and its byte size (a
    /// multiple of 4; 0 when no buffer view is bound) at index `slot` of the sizes array
    /// (`uav_sizes_slot`), as vmmate-dxil's SRV buffers.
    pub srv_buffers: Vec<SrvBufferBinding>,
}

/// A raw / structured SRV t# read through a device buffer at `[[buffer(slot)]]` (slot < 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SrvBufferBinding {
    pub register: u32,
    pub slot: u32,
}

impl ShaderResources {
    /// Bit n = cb n is read (bound at CBUFFER_SLOT_BASE + n).
    pub fn cbuffer_mask(&self) -> u16 {
        self.constant_buffers
            .iter()
            .fold(0, |m, b| m | 1 << b.register)
    }

    /// Bit n = t n is read (bound at texture(n)).
    pub fn texture_mask(&self) -> u128 {
        self.textures.iter().fold(0, |m, b| m | 1 << b.register)
    }

    /// Bit n = s n is used (bound at sampler(n)).
    pub fn sampler_mask(&self) -> u16 {
        self.samplers.iter().fold(0, |m, b| m | 1 << b.register)
    }
}

/// A translated shader.
#[derive(Debug, Clone)]
pub struct Translated {
    pub kind: ShaderKind,
    pub source: String,
    pub entry: &'static str,
    /// Vertex inputs as (semantic, index, Metal attribute index, D3D component type);
    /// a compact view of `inputs` kept for existing callers.
    pub vertex_inputs: Vec<(String, u32, u32, u32)>,
    /// Vertex shader inputs fed by the input layout (empty for other stages).
    pub inputs: Vec<VertexInput>,
    /// Constant buffers, textures, samplers and UAVs with their Metal slots.
    pub resources: ShaderResources,
    /// Compute shaders: dispatch with this threadsPerThreadgroup (dcl_thread_group).
    pub threads_per_group: Option<[u32; 3]>,
    /// Vertex shaders: writes SV_RenderTargetArrayIndex (`[[render_target_array_index]]`;
    /// Metal pipelines then need their input primitive topology class).
    pub writes_layer: bool,
    /// Pixel shaders: bit n = SV_Target n is written (0 for other stages). Metal refuses
    /// a pipeline that blends into an attachment the fragment function does not write.
    pub color_outputs: u8,
    /// Pixel shaders: writes SV_Depth / SV_DepthGreaterEqual / SV_DepthLessEqual (reflects
    /// the shader even when translated with [`Options::drop_depth`]). Classic Metal refuses
    /// a pipeline whose fragment function has `[[depth(...)]]` without a depth attachment.
    pub writes_depth: bool,
    /// Translated with MslOpt::SPECLOAD (the AIR path emits its guarded reads to match). The GS
    /// and tessellation builders, whose output AIR never takes, leave it false.
    pub specload: bool,
    /// Translated with MslOpt::HWLD (the AIR path reads its textures the same way).
    pub hwld: bool,
}

/// Value domain an instruction reads/writes in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    F,
    U,
    I,
}

#[derive(Default)]
struct Resources {
    /// register -> (msl texture type, sampled component type)
    textures: std::collections::BTreeMap<u32, resource::Srv>,
    samplers: std::collections::BTreeMap<u32, bool>,
    /// (texture, sampler) registers of every sample, gather and lod instruction.
    sample_pairs: std::collections::BTreeSet<(u32, u32)>,
    /// Textures used for comparison sampling: Metal only compares on depth textures.
    depth: std::collections::BTreeSet<u32>,
    cbuffers: std::collections::BTreeMap<u32, u32>,
    /// Constant buffers whose size the declaration gives (not the 4096-row default).
    cb_sized: std::collections::BTreeSet<u32>,
    /// MslOpt::CB in effect (set by translate_with only): the sized constant buffers are
    /// references to `VmmCb#` structs, read as `cb#.v[row]`.
    cb_refs: bool,
    /// MslOpt::SRVBUF: raw / structured SRV t# -> its `device const uint *` buffer slot.
    srv_buffers: std::collections::BTreeMap<u32, u32>,
    temps: u32,
    indexable: Vec<(u32, u32)>,
    icb: Vec<u32>,
    /// PS input register -> interpolation qualifier
    interp: std::collections::BTreeMap<u32, &'static str>,
    uavs: std::collections::BTreeMap<u32, UavKind>,
    /// Typed UAVs the shader reads (writes to them need a texture fence).
    uav_reads: std::collections::BTreeSet<u32>,
    /// Typed UAVs the shader writes (store_uav_typed or atomics).
    uav_writes: std::collections::BTreeSet<u32>,
    /// Raw / structured UAVs whose hidden counter the shader updates (imm_atomic_alloc,
    /// imm_atomic_consume).
    uav_counters: std::collections::BTreeSet<u32>,
    /// UAVs declared globallycoherent while [`coherent`] is on: declared device-coherent
    /// (`COHERENT_BUFFER` / `COHERENT_TEXTURE`).
    coherent: std::collections::BTreeSet<u32>,
    tgsm: std::collections::BTreeMap<u32, Tgsm>,
    thread_group: Option<[u32; 3]>,
    early_depth: bool,
    /// A compute kernel's loop reports a spent budget ([`loop_budget_head`]): it reads its hit
    /// word's address from the UAV sizes table.
    loop_hits: bool,
}

impl Resources {
    /// Whether cb{n} is declared as a reference to its sized struct.
    fn cb_ref(&self, n: u32) -> bool {
        self.cb_refs && self.cb_sized.contains(&n)
    }

    /// Access qualifier of typed UAV u{n}.
    fn uav_access(&self, n: u32) -> UavAccess {
        UavAccess::of(self.uav_reads.contains(&n), self.uav_writes.contains(&n))
    }
}

fn lane(i: u8) -> char {
    ['x', 'y', 'z', 'w'][i as usize & 3]
}

fn mask_str(m: u8) -> String {
    (0..4).filter(|i| m & (1 << i) != 0).map(lane).collect()
}

struct Gen<'a> {
    kind: ShaderKind,
    res: Resources,
    out: String,
    indent: usize,
    ins_sig: &'a [SigElement],
    outs_sig: &'a [SigElement],
    /// The last emitted line is a top-level `return` (no trailing return needed).
    returned: bool,
    /// The statement `ret` translates to.
    ret: String,
    /// Sizes of v[] and o[].
    nin: u32,
    nout: u32,
    /// Open control-flow constructs ("if", "else", "loop", "switch").
    flow: Vec<&'static str>,
    opts: Options,
    /// Geometry shaders: vertices per input primitive (inputs are `v[vertex][register]`).
    gs_verts: u32,
    /// A loop spent the loop budget ([`loop_budget`]): the function declares `vmm_spin`.
    uses_spin: bool,
    /// ... and a loop whose body holds a thread group sync spent the group-uniform one
    /// ([`loop_budget_group_head`]): the function also declares `vmm_spin_g`.
    uses_spin_g: bool,
    /// Token offsets of the `loop` instructions whose body holds a thread group sync
    /// ([`group_sync_loops`]).
    group_loops: std::collections::HashSet<usize>,
    /// Tessellation stages: where control points, patch constants and the stage's system
    /// values live (`tess.rs`).
    tess: Option<tess::TessRegs>,
    /// Values the body reads by name, declared at its top by [`Gen::take_body`] (name ->
    /// declaration): `MslOpt::SPECLOAD`'s texture sizes and a guarded ld's alpha default.
    dims: std::collections::BTreeMap<String, String>,
    /// The D3D12 root binding model ([`translate_root`]): the layout, and the declarations
    /// [`Gen::root_parts`] made from it (taken by `io::assemble`).
    root: Option<root::RootLayout>,
    root_parts: Option<rootbind::RootParts>,
    /// Shader Model 5.1: resource operands are (range id, register[, row]) and declarations
    /// (id, lower, upper) plus a register space.
    sm51: bool,
    /// Declared resources: (`root::ResClass` as u8, id) -> (lower register, upper register,
    /// space). SM 5.0: lower = upper = id, space 0.
    ranges: std::collections::BTreeMap<(u8, u32), (u32, u32, u32)>,
    /// Root model: constant buffers read through descriptor-table records, whose reads are
    /// checked against the record's size ([`Gen::checked_cb`]).
    cb_checked: std::collections::BTreeSet<u32>,
}

impl Gen<'_> {
    /// The body translated so far, led by the declarations of the values it reads by name
    /// (`Gen::dims`).
    pub(super) fn take_body(&mut self) -> String {
        let mut s = String::new();
        for decl in std::mem::take(&mut self.dims).into_values() {
            let _ = writeln!(s, "    {decl}");
        }
        s.push_str(&std::mem::take(&mut self.out));
        s
    }

    fn line(&mut self, s: &str) {
        self.returned = false;
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
        self.out.push_str(s);
        self.out.push('\n');
    }

    fn push_flow(&mut self, f: &'static str) {
        self.flow.push(f);
        self.indent += 1;
    }

    /// Close the innermost construct, which must be one of `open`.
    fn pop_flow(&mut self, open: &[&str], by: &str) -> Result<()> {
        match self.flow.pop() {
            Some(f) if open.contains(&f) => {
                self.indent -= 1;
                Ok(())
            }
            other => Err(TranslateError::Malformed(format!(
                "{by} does not match {}",
                other.unwrap_or("nothing")
            ))),
        }
    }

    /// `name[index]` with the index kept inside an array of `len` elements: an
    /// immediate index out of range is malformed bytecode; a relative index is clamped
    /// (D3D leaves out-of-range relative indexing undefined, and the GPU access must
    /// stay in bounds whatever the bytecode says). `zero_oob` instead yields zeros for
    /// an out-of-range relative read (constant buffers: D3D returns 0).
    fn bounded(&self, name: &str, ix: Option<&Index>, len: u32, zero_oob: bool) -> Result<String> {
        let len = len.max(1);
        let Some(ix) = ix else {
            return Ok(format!("{name}[0]"));
        };
        let Some(r) = &ix.rel else {
            if ix.imm >= u64::from(len) {
                return Err(TranslateError::Malformed(format!(
                    "{name}[{}] out of range (size {len})",
                    ix.imm
                )));
            }
            return Ok(format!("{name}[{}]", ix.imm));
        };
        // relative operands select one component
        let v = self.src(r, Ty::U)?;
        let i = format!("(({v}).x + {}u)", ix.imm as u32);
        let at = format!("{name}[min({i}, {}u)]", len - 1);
        Ok(if zero_oob {
            format!("select(float4(0.0), {at}, {i} < {len}u)")
        } else {
            at
        })
    }

    /// The register file index `n` of an operand (first index), checked.
    fn reg_index(op: &Operand, n: usize) -> Result<u32> {
        match op.indices.get(n) {
            Some(i) if i.rel.is_none() && i.imm <= u64::from(u32::MAX) => Ok(i.imm as u32),
            _ => Err(TranslateError::Malformed(format!(
                "operand of register type {:#x} lacks immediate index {n}",
                op.ty
            ))),
        }
    }

    /// The register as a float4 lvalue/rvalue (before swizzle and modifiers).
    fn reg_base(&self, op: &Operand) -> Result<String> {
        let ix = |n: usize| op.indices.get(n);
        Ok(match op.ty {
            reg::TEMP => self.bounded("r", ix(0), self.res.temps, false)?,
            reg::INPUT_CONTROL_POINT
            | reg::OUTPUT_CONTROL_POINT
            | reg::INPUT_PATCH_CONSTANT
            | reg::OUTPUT_CONTROL_POINT_ID
            | reg::INPUT_FORK_INSTANCE_ID
            | reg::INPUT_JOIN_INSTANCE_ID
            | reg::INPUT_DOMAIN_POINT
                if self.tess.is_some() =>
            {
                self.tess_reg(op)?
            }
            reg::INPUT | reg::INPUT_PRIMITIVEID if self.tess.is_some() => self.tess_reg(op)?,
            reg::INPUT if self.gs_verts > 0 => {
                let vtx = self.bounded("v", ix(0), self.gs_verts, false)?;
                self.bounded(&vtx, ix(1), self.nin, false)?
            }
            reg::INPUT => self.bounded("v", ix(0), self.nin, false)?,
            reg::INPUT_PRIMITIVEID if self.kind == ShaderKind::Geometry => {
                "as_type<float4>(uint4(vmm_primid, 0u, 0u, 0u))".into()
            }
            reg::INPUT_GS_INSTANCE_ID if self.kind == ShaderKind::Geometry => {
                "as_type<float4>(uint4(vmm_gsi, 0u, 0u, 0u))".into()
            }
            reg::OUTPUT => self.bounded("o", ix(0), self.nout, false)?,
            reg::INDEXABLE_TEMP => {
                let n = Self::reg_index(op, 0)?;
                let len = self
                    .res
                    .indexable
                    .iter()
                    .find(|x| x.0 == n)
                    .map(|x| x.1)
                    .ok_or_else(|| TranslateError::Malformed(format!("x{n} not declared")))?;
                self.bounded(&format!("x{n}"), ix(1), len, false)?
            }
            reg::CONSTANT_BUFFER => {
                let n = Self::reg_index(op, 0)?;
                let len = *self
                    .res
                    .cbuffers
                    .get(&n)
                    .ok_or_else(|| TranslateError::Malformed(format!("cb{n} not declared")))?;
                let name = if self.res.cb_ref(n) {
                    format!("cb{n}.v")
                } else {
                    format!("cb{n}")
                };
                // SM 5.1: cb[id][register][row]
                let row = ix(if self.sm51 { 2 } else { 1 });
                if self.cb_checked.contains(&n) {
                    return self.checked_cb(n, row, len);
                }
                self.bounded(&name, row, len, true)?
            }
            reg::IMMEDIATE_CONSTANT_BUFFER => {
                if self.res.icb.is_empty() {
                    return Err(TranslateError::Malformed(
                        "immediate constant buffer not declared".into(),
                    ));
                }
                let len = self.res.icb.len().div_ceil(4) as u32;
                format!(
                    "as_type<float4>({})",
                    self.bounded("icb", ix(0), len, false)?
                )
            }
            reg::NULL => "null_reg".into(),
            // compute thread ids (kernel parameters, see io::assemble)
            reg::INPUT_THREAD_ID | reg::INPUT_THREAD_GROUP_ID | reg::INPUT_THREAD_ID_IN_GROUP
                if self.kind == ShaderKind::Compute =>
            {
                let p = match op.ty {
                    reg::INPUT_THREAD_ID => "vmm_tid",
                    reg::INPUT_THREAD_GROUP_ID => "vmm_gid",
                    _ => "vmm_ltid",
                };
                format!("as_type<float4>(uint4({p}, 0u))")
            }
            reg::INPUT_THREAD_ID_IN_GROUP_FLATTENED if self.kind == ShaderKind::Compute => {
                "as_type<float4>(uint4(vmm_lidx, 0u, 0u, 0u))".into()
            }
            reg::IMMEDIATE32 => {
                let first = op.imm.first().copied().unwrap_or(0);
                let w = |i: usize| op.imm.get(i).copied().unwrap_or(first);
                format!(
                    "as_type<float4>(uint4({:#x}u, {:#x}u, {:#x}u, {:#x}u))",
                    w(0),
                    w(1),
                    w(2),
                    w(3)
                )
            }
            t => return unsupported(format!("register type {t:#x}")),
        })
    }

    /// Read an operand as a 4-component value of type `ty`, swizzled, with modifiers.
    fn src(&self, op: &Operand, ty: Ty) -> Result<String> {
        let base = self.reg_base(op)?;
        let sw = match op.select {
            Select::Swizzle(s) => format!(".{}", s.iter().map(|c| lane(*c)).collect::<String>()),
            Select::Select1(c) => {
                format!(".{}", std::iter::repeat_n(lane(c), 4).collect::<String>())
            }
            Select::Mask(_) | Select::None => {
                if op.components == 1 && op.ty == reg::IMMEDIATE32 {
                    ".xxxx".into()
                } else {
                    String::new()
                }
            }
        };
        let mut e = match ty {
            Ty::F => format!("{base}{sw}"),
            Ty::U => format!("as_type<uint4>({base}{sw})"),
            Ty::I => format!("as_type<int4>({base}{sw})"),
        };
        match (op.modifier, ty) {
            (0, _) => {}
            (1, _) => e = format!("(-{e})"),
            (2, _) => e = format!("abs({e})"),
            (3, _) => e = format!("(-abs({e}))"),
            (m, _) => return unsupported(format!("operand modifier {m}")),
        }
        Ok(e)
    }

    /// Assign a 4-component value of type `ty` to destination `dst` (masked).
    fn store(&mut self, dst: &Operand, value: &str, ty: Ty, saturate: bool) -> Result<()> {
        if dst.ty == reg::NULL {
            return Ok(());
        }
        let mask = match dst.select {
            Select::Mask(m) => m,
            _ => 0xf,
        };
        // scalar outputs live in o_s (x depth, y coverage mask, z stencil reference)
        let scalar = match dst.ty {
            reg::OUTPUT_DEPTH | reg::OUTPUT_DEPTH_GREATER_EQUAL | reg::OUTPUT_DEPTH_LESS_EQUAL => {
                Some('x')
            }
            reg::OUTPUT_COVERAGE_MASK => Some('y'),
            reg::OUTPUT_STENCIL_REF => Some('z'),
            _ => None,
        };
        if let Some(l) = scalar {
            let v = format!("({value}).x");
            let v = match ty {
                Ty::F if saturate => format!("saturate({v})"),
                Ty::F => v,
                _ => format!("as_type<float>({v})"),
            };
            self.line(&format!("o_s.{l} = {v};"));
            return Ok(());
        }
        let mut v = match ty {
            Ty::F => value.to_string(),
            _ => format!("as_type<float4>({value})"),
        };
        if saturate && ty == Ty::F {
            v = format!("saturate({v})");
        }
        let m = mask_str(mask);
        let base = self.reg_base(dst)?;
        self.line(&format!("{base}.{m} = ({v}).{m};"));
        Ok(())
    }

    fn binary(
        &mut self,
        ins: &Instruction,
        ty: Ty,
        f: impl Fn(&str, &str) -> String,
    ) -> Result<()> {
        let a = self.src(&ins.operands[1], ty)?;
        let b = self.src(&ins.operands[2], ty)?;
        self.store(&ins.operands[0], &f(&a, &b), ty, ins.saturate)
    }

    fn unary(
        &mut self,
        ins: &Instruction,
        ty: Ty,
        out_ty: Ty,
        f: impl Fn(&str) -> String,
    ) -> Result<()> {
        let a = self.src(&ins.operands[1], ty)?;
        self.store(&ins.operands[0], &f(&a), out_ty, ins.saturate)
    }

    /// Two-destination instructions (operands: dst0, dst1, a, b): sources are read into
    /// locals first, so a destination aliasing a source cannot corrupt the second result.
    fn two_results(
        &mut self,
        ins: &Instruction,
        src: Ty,
        out: Ty,
        exprs: &[&str; 2],
    ) -> Result<()> {
        let decl = |t: Ty| match t {
            Ty::F => "float4",
            Ty::U => "uint4",
            Ty::I => "int4",
        };
        let mut decls = Vec::new();
        for (i, n) in ["vmm_a", "vmm_b"].iter().enumerate() {
            if let Some(op) = ins.operands.get(2 + i) {
                decls.push(format!("{} {n} = {};", decl(src), self.src(op, src)?));
            }
        }
        self.open(&decls);
        self.store(&ins.operands[0], exprs[0], out, ins.saturate)?;
        self.store(&ins.operands[1], exprs[1], out, ins.saturate)?;
        self.close();
        Ok(())
    }

    /// D3D comparisons write all-ones / zero masks per component.
    fn compare(&mut self, ins: &Instruction, ty: Ty, op: &str) -> Result<()> {
        let (x, y) = (&ins.operands[1], &ins.operands[2]);
        let v = if ty == Ty::F && x == y && (op == "==" || op == "!=") {
            let bits = self.src(
                &Operand {
                    modifier: 0,
                    ..x.clone()
                },
                Ty::U,
            )?;
            let nan = if op == "!=" { ">" } else { "<=" };
            format!(
                "select(uint4(0u), uint4(0xffffffffu), ({bits} & 0x7fffffffu) {nan} 0x7f800000u)"
            )
        } else {
            let a = self.src(x, ty)?;
            let b = self.src(y, ty)?;
            format!("select(uint4(0u), uint4(0xffffffffu), {a} {op} {b})")
        };
        self.store(&ins.operands[0], &v, Ty::U, false)
    }

    fn cond(&self, ins: &Instruction) -> Result<String> {
        let c = self.src(&ins.operands[0], Ty::U)?;
        // control bit 18 of the opcode token (bit 7 of `controls`): test nonzero
        let nz = (ins.controls >> 7) & 1 != 0;
        Ok(format!("({c}.x {} 0u)", if nz { "!=" } else { "==" }))
    }

    fn instruction(&mut self, ins: &Instruction) -> Result<()> {
        let name = ins.op.name;
        match name {
            // declarations are collected beforehand
            n if n.starts_with("dcl_") || n == "customdata" || n == "nop" => {}
            "mov" => self.unary(ins, Ty::F, Ty::F, |a| a.into())?,
            "movc" => {
                let c = self.src(&ins.operands[1], Ty::U)?;
                let a = self.src(&ins.operands[2], Ty::F)?;
                let b = self.src(&ins.operands[3], Ty::F)?;
                self.store(
                    &ins.operands[0],
                    &format!("select({b}, {a}, {c} != 0u)"),
                    Ty::F,
                    ins.saturate,
                )?;
            }
            "add" => self.binary(ins, Ty::F, |a, b| format!("({a} + {b})"))?,
            "mul" => self.binary(ins, Ty::F, |a, b| format!("({a} * {b})"))?,
            "div" => self.binary(ins, Ty::F, |a, b| format!("({a} / {b})"))?,
            "min" => self.binary(ins, Ty::F, |a, b| format!("fmin({a}, {b})"))?,
            "max" => self.binary(ins, Ty::F, |a, b| format!("fmax({a}, {b})"))?,
            "mad" => {
                let a = self.src(&ins.operands[1], Ty::F)?;
                let b = self.src(&ins.operands[2], Ty::F)?;
                let c = self.src(&ins.operands[3], Ty::F)?;
                self.store(
                    &ins.operands[0],
                    &format!("fma({a}, {b}, {c})"),
                    Ty::F,
                    ins.saturate,
                )?;
            }
            "dp2" | "dp3" | "dp4" => {
                let n = &name[2..];
                let a = self.src(&ins.operands[1], Ty::F)?;
                let b = self.src(&ins.operands[2], Ty::F)?;
                let sw = match n {
                    "2" => ".xy",
                    "3" => ".xyz",
                    _ => "",
                };
                self.store(
                    &ins.operands[0],
                    &format!("float4(dot(({a}){sw}, ({b}){sw}))"),
                    Ty::F,
                    ins.saturate,
                )?;
            }
            "sqrt" => self.unary(ins, Ty::F, Ty::F, |a| format!("sqrt({a})"))?,
            "rsq" => self.unary(ins, Ty::F, Ty::F, |a| format!("rsqrt({a})"))?,
            "rcp" => self.unary(ins, Ty::F, Ty::F, |a| format!("(1.0 / {a})"))?,
            "exp" => self.unary(ins, Ty::F, Ty::F, |a| format!("exp2({a})"))?,
            "log" => self.unary(ins, Ty::F, Ty::F, |a| format!("log2({a})"))?,
            "frc" => self.unary(ins, Ty::F, Ty::F, |a| format!("fract({a})"))?,
            "round_ni" => self.unary(ins, Ty::F, Ty::F, |a| format!("floor({a})"))?,
            "round_pi" => self.unary(ins, Ty::F, Ty::F, |a| format!("ceil({a})"))?,
            "round_z" => self.unary(ins, Ty::F, Ty::F, |a| format!("trunc({a})"))?,
            "round_ne" => self.unary(ins, Ty::F, Ty::F, |a| format!("rint({a})"))?,
            "deriv_rtx" | "deriv_rtx_coarse" | "deriv_rtx_fine" => {
                self.unary(ins, Ty::F, Ty::F, |a| format!("dfdx({a})"))?
            }
            "deriv_rty" | "deriv_rty_coarse" | "deriv_rty_fine" => {
                self.unary(ins, Ty::F, Ty::F, |a| format!("dfdy({a})"))?
            }
            "sincos" => self.two_results(ins, Ty::F, Ty::F, &["sin(vmm_a)", "cos(vmm_a)"])?,
            "eq" => self.compare(ins, Ty::F, "==")?,
            "ne" => self.compare(ins, Ty::F, "!=")?,
            "lt" => self.compare(ins, Ty::F, "<")?,
            "ge" => self.compare(ins, Ty::F, ">=")?,
            "ieq" => self.compare(ins, Ty::I, "==")?,
            "ine" => self.compare(ins, Ty::I, "!=")?,
            "ilt" => self.compare(ins, Ty::I, "<")?,
            "ige" => self.compare(ins, Ty::I, ">=")?,
            "ult" => self.compare(ins, Ty::U, "<")?,
            "uge" => self.compare(ins, Ty::U, ">=")?,
            "and" => self.binary(ins, Ty::U, |a, b| format!("({a} & {b})"))?,
            "or" => self.binary(ins, Ty::U, |a, b| format!("({a} | {b})"))?,
            "xor" => self.binary(ins, Ty::U, |a, b| format!("({a} ^ {b})"))?,
            "not" => self.unary(ins, Ty::U, Ty::U, |a| format!("(~{a})"))?,
            "iadd" => self.binary(ins, Ty::U, |a, b| format!("({a} + {b})"))?,
            "ineg" => self.unary(ins, Ty::I, Ty::I, |a| format!("(-{a})"))?,
            "imax" => self.binary(ins, Ty::I, |a, b| format!("max({a}, {b})"))?,
            "imin" => self.binary(ins, Ty::I, |a, b| format!("min({a}, {b})"))?,
            "umax" => self.binary(ins, Ty::U, |a, b| format!("max({a}, {b})"))?,
            "umin" => self.binary(ins, Ty::U, |a, b| format!("min({a}, {b})"))?,
            "ishl" => self.binary(ins, Ty::U, |a, b| format!("({a} << ({b} & 31u))"))?,
            "ushr" => self.binary(ins, Ty::U, |a, b| format!("({a} >> ({b} & 31u))"))?,
            "ishr" => {
                let a = self.src(&ins.operands[1], Ty::I)?;
                let b = self.src(&ins.operands[2], Ty::U)?;
                self.store(
                    &ins.operands[0],
                    &format!("({a} >> int4({b} & 31u))"),
                    Ty::I,
                    false,
                )?;
            }
            "imad" | "umad" => {
                let t = if name == "imad" { Ty::I } else { Ty::U };
                let a = self.src(&ins.operands[1], t)?;
                let b = self.src(&ins.operands[2], t)?;
                let c = self.src(&ins.operands[3], t)?;
                self.store(&ins.operands[0], &format!("({a} * {b} + {c})"), t, false)?;
            }
            "imul" | "umul" => {
                let t = if name == "imul" { Ty::I } else { Ty::U };
                self.two_results(ins, t, t, &["mulhi(vmm_a, vmm_b)", "(vmm_a * vmm_b)"])?
            }
            // D3D: division by zero yields 0xffffffff for both results
            "udiv" => self.two_results(
                ins,
                Ty::U,
                Ty::U,
                &[
                    "select(vmm_a / max(vmm_b, uint4(1u)), uint4(0xffffffffu), vmm_b == 0u)",
                    "select(vmm_a % max(vmm_b, uint4(1u)), uint4(0xffffffffu), vmm_b == 0u)",
                ],
            )?,
            // dst0 = c ? b : a, dst1 = c ? a : b
            "swapc" => {
                let c = self.src(&ins.operands[2], Ty::U)?;
                let a = self.src(&ins.operands[3], Ty::F)?;
                let b = self.src(&ins.operands[4], Ty::F)?;
                self.open(&[
                    format!("bool4 vmm_c = {c} != 0u;"),
                    format!("float4 vmm_a = {a};"),
                    format!("float4 vmm_b = {b};"),
                ]);
                self.store(&ins.operands[0], "select(vmm_a, vmm_b, vmm_c)", Ty::F, false)?;
                self.store(&ins.operands[1], "select(vmm_b, vmm_a, vmm_c)", Ty::F, false)?;
                self.close();
            }
            "itof" => self.unary(ins, Ty::I, Ty::F, |a| format!("float4({a})"))?,
            "utof" => self.unary(ins, Ty::U, Ty::F, |a| format!("float4({a})"))?,
            // D3D: NaN -> 0, out of range saturates. MslOpt::HWLD: the GPU's conversion does the
            // same (MSL 8.6: NaN -> 0, round toward zero; saturation proven by the self-test), but
            // the compiler folds a constant out-of-range conversion to poison, so an immediate
            // source keeps the explicit form. The explicit form tests NaN by the unmodified
            // operand's bits, which fast math cannot fold (880 row 129 N1)
            "ftoi" => {
                let hw = self.opts.msl.has(MslOpt::HWLD) && ins.operands[1].ty != reg::IMMEDIATE32;
                let bits = self.src(
                    &Operand {
                        modifier: 0,
                        ..ins.operands[1].clone()
                    },
                    Ty::U,
                )?;
                self.unary(ins, Ty::F, Ty::I, |a| {
                    if hw {
                        format!("int4({a})")
                    } else {
                        format!(
                            "select(select(int4(clamp({a}, -2147483648.0, 2147483520.0)), int4(0x7fffffff), {a} >= 2147483648.0), int4(0), ({bits} & 0x7fffffffu) > 0x7f800000u)"
                        )
                    }
                })?
            }
            "ftou" => {
                let hw = self.opts.msl.has(MslOpt::HWLD) && ins.operands[1].ty != reg::IMMEDIATE32;
                let bits = self.src(
                    &Operand {
                        modifier: 0,
                        ..ins.operands[1].clone()
                    },
                    Ty::U,
                )?;
                self.unary(ins, Ty::F, Ty::U, |a| {
                    if hw {
                        format!("uint4({a})")
                    } else {
                        format!(
                            "select(select(uint4(clamp({a}, 0.0, 4294967040.0)), uint4(0xffffffffu), {a} >= 4294967296.0), uint4(0u), ({bits} & 0x7fffffffu) > 0x7f800000u)"
                        )
                    }
                })?
            }
            "countbits" => self.unary(ins, Ty::U, Ty::U, |a| format!("popcount({a})"))?,
            "bfrev" => self.unary(ins, Ty::U, Ty::U, |a| format!("reverse_bits({a})"))?,
            // bit index counted from the MSB; 0xffffffff when no bit is found
            "firstbit_hi" => self.unary(ins, Ty::U, Ty::U, |a| {
                format!("select(clz({a}), uint4(0xffffffffu), {a} == 0u)")
            })?,
            "firstbit_lo" => self.unary(ins, Ty::U, Ty::U, |a| {
                format!("select(ctz({a}), uint4(0xffffffffu), {a} == 0u)")
            })?,
            // first bit differing from the sign bit, from the MSB (none for 0 and -1)
            "firstbit_shi" => self.unary(ins, Ty::I, Ty::U, |a| {
                format!(
                    "select(clz(as_type<uint4>({a} ^ ({a} >> 31))), uint4(0xffffffffu), {a} == 0 || {a} == -1)"
                )
            })?,
            "ubfe" | "ibfe" => {
                let w = self.src(&ins.operands[1], Ty::U)?;
                let o = self.src(&ins.operands[2], Ty::U)?;
                let x = self.src(&ins.operands[3], Ty::U)?;
                self.open(&[
                    format!("uint4 vmm_w = {w} & 31u;"),
                    format!("uint4 vmm_o = {o} & 31u;"),
                    format!("uint4 vmm_x = {x};"),
                ]);
                // width 0 -> 0; width + offset < 32 -> field; else plain shift
                let (shl, shr) = if name == "ubfe" {
                    (
                        "((vmm_x << ((32u - vmm_w - vmm_o) & 31u)) >> ((32u - vmm_w) & 31u))",
                        "(vmm_x >> vmm_o)",
                    )
                } else {
                    (
                        "as_type<uint4>(as_type<int4>(vmm_x << ((32u - vmm_w - vmm_o) & 31u)) >> as_type<int4>((32u - vmm_w) & 31u))",
                        "as_type<uint4>(as_type<int4>(vmm_x) >> as_type<int4>(vmm_o))",
                    )
                };
                let v = format!(
                    "select(select({shr}, {shl}, vmm_w + vmm_o < 32u), uint4(0u), vmm_w == 0u)"
                );
                self.store(&ins.operands[0], &v, Ty::U, false)?;
                self.close();
            }
            "bfi" => {
                let w = self.src(&ins.operands[1], Ty::U)?;
                let o = self.src(&ins.operands[2], Ty::U)?;
                let ins_v = self.src(&ins.operands[3], Ty::U)?;
                let base = self.src(&ins.operands[4], Ty::U)?;
                self.open(&[
                    format!("uint4 vmm_o = {o} & 31u;"),
                    format!("uint4 vmm_m = ((uint4(1u) << ({w} & 31u)) - 1u) << vmm_o;"),
                ]);
                let v = format!("((({ins_v}) << vmm_o) & vmm_m) | (({base}) & ~vmm_m)");
                self.store(&ins.operands[0], &v, Ty::U, false)?;
                self.close();
            }
            "f32tof16" => self.unary(ins, Ty::F, Ty::U, |a| {
                format!("uint4(as_type<ushort4>(half4({a})))")
            })?,
            "f16tof32" => self.unary(ins, Ty::U, Ty::F, |a| {
                format!("float4(as_type<half4>(ushort4({a} & 0xffffu)))")
            })?,
            "switch" => {
                let c = self.src(&ins.operands[0], Ty::I)?;
                self.line(&format!("switch (({c}).x) {{"));
                self.push_flow("switch");
            }
            "case" | "default" => {
                if self.flow.last() != Some(&"switch") {
                    return Err(TranslateError::Malformed(format!(
                        "{name} outside a switch"
                    )));
                }
                // the null statement keeps a label valid even right before `}`
                if name == "default" {
                    self.line("default: ;");
                } else {
                    let op = &ins.operands[0];
                    let v = match (op.ty, op.imm.first()) {
                        (reg::IMMEDIATE32, Some(v)) => *v as i32,
                        _ => {
                            return Err(TranslateError::Malformed(
                                "case without an immediate value".into(),
                            ));
                        }
                    };
                    self.line(&format!("case {v}: ;"));
                }
            }
            n if is_double(n) => {
                return unsupported(format!(
                    "double-precision {n} (Metal has no 64-bit floating point)"
                ));
            }
            "eval_centroid" | "eval_sample_index" | "eval_snapped" => {
                return unsupported(format!(
                    "{name} (needs Metal interpolant<> pixel inputs; not implemented)"
                ));
            }
            "label" | "call" | "callc" | "interface_call" => {
                return unsupported(format!("{name} (subroutines / class linkage)"));
            }
            "sample_pos" => {
                return unsupported("sample_pos (Metal has no sample position query)");
            }
            "msad" => return unsupported("msad (masked sum of absolute differences)"),
            n if n.ends_with("_feedback") || n == "check_access_fully_mapped" => {
                return unsupported(format!(
                    "{n} (SM5.1 tiled-resource residency feedback, not in D3D11.0)"
                ));
            }
            "if" => {
                let c = self.cond(ins)?;
                self.line(&format!("if {c} {{"));
                self.push_flow("if");
            }
            "else" => {
                self.pop_flow(&["if"], name)?;
                self.line("} else {");
                self.push_flow("else");
            }
            "endif" | "endloop" | "endswitch" => {
                let open: &[&str] = match name {
                    "endif" => &["if", "else"],
                    "endloop" => &["loop"],
                    _ => &["switch"],
                };
                self.pop_flow(open, name)?;
                self.line("}");
            }
            "loop" => {
                self.line("while (true) {");
                // compute kernels of the slot model report a spent budget (the root model
                // binds no sizes table: its vmm_uav_bytes is a local, as in vmmate-dxil)
                let report = self.kind == ShaderKind::Compute && self.root.is_none();
                let group = self.group_loops.contains(&ins.at);
                let head = if group {
                    loop_budget_group_head(loop_budget(), report)
                } else {
                    loop_budget_head(loop_budget(), report)
                };
                if let Some(h) = head {
                    self.uses_spin = true;
                    self.uses_spin_g |= group;
                    self.res.loop_hits |= report;
                    self.line(&format!("    {h}"));
                }
                self.push_flow("loop");
            }
            "break" | "continue" | "breakc" | "continuec" => {
                // break leaves the innermost loop or switch, continue the innermost loop
                let target: &[&str] = if name.starts_with("break") {
                    &["loop", "switch"]
                } else {
                    &["loop"]
                };
                if !self.flow.iter().any(|f| target.contains(f)) {
                    return Err(TranslateError::Malformed(format!("{name} outside a loop")));
                }
                let w = if name.starts_with("break") {
                    "break"
                } else {
                    "continue"
                };
                if name.ends_with('c') {
                    let c = self.cond(ins)?;
                    self.line(&format!("if {c} {w};"));
                } else {
                    self.line(&format!("{w};"));
                }
            }
            "discard" => {
                let c = self.cond(ins)?;
                self.line(&format!("if {c} discard_fragment();"));
            }
            // Geometry shader output (gs.rs): stream 0 is rasterized; other streams only
            // feed stream output, which is not executed, so their vertices are dropped.
            "emit" | "cut" | "emit_stream" | "cut_stream" | "emitthencut" | "emitthencut_stream"
                if self.kind == ShaderKind::Geometry =>
            {
                let stream = ins.operands.first().and_then(|o| o.indices.first()).map_or(0, |i| i.imm);
                if stream == 0 {
                    if name.starts_with("emit") {
                        self.line("vmm_emit(vmm_e, o);");
                    }
                    if name.contains("cut") {
                        self.line("vmm_e.strip = 0u;");
                    }
                }
            }
            "ret" => {
                let r = self.ret.clone();
                self.line(&r);
                self.returned = self.indent == 1;
            }
            "retc" => {
                let c = self.cond(ins)?;
                let r = self.ret.clone();
                self.line(&format!("if {c} {r}"));
            }
            "sample" | "sample_b" | "sample_l" | "sample_d" | "sample_c" | "sample_c_lz" => {
                self.sample(ins)?
            }
            "gather4" | "gather4_c" | "gather4_po" | "gather4_po_c" => self.gather(ins)?,
            "ld" | "ld_ms" => self.load(ins)?,
            "resinfo" => self.resinfo(ins)?,
            "sample_info" => self.sample_info(ins)?,
            "lod" => self.lod(ins)?,
            "bufinfo" => self.bufinfo(ins)?,
            "ld_raw" | "ld_structured" => self.mem_load(ins)?,
            "store_raw" | "store_structured" => self.mem_store(ins)?,
            "ld_uav_typed" | "store_uav_typed" => self.uav_typed(ins)?,
            n if n.starts_with("atomic_") || n.starts_with("imm_atomic_") => self.atomic(ins)?,
            "sync" => self.sync(ins)?,
            other => return unsupported(format!("opcode {other}")),
        }
        Ok(())
    }
}

fn shader_resources(res: &Resources) -> ShaderResources {
    ShaderResources {
        constant_buffers: res
            .cbuffers
            .iter()
            .map(|(&register, &vec4s)| ConstantBufferBinding {
                register,
                slot: CBUFFER_SLOT_BASE + register,
                vec4s,
            })
            .collect(),
        textures: res
            .textures
            .iter()
            .filter(|(n, _)| !res.srv_buffers.contains_key(n))
            .map(|(&register, srv)| TextureBinding {
                register,
                slot: register,
                kind: match (srv.kind, srv.dim) {
                    (SrvKind::Raw, _) => TextureKind::RawBuffer,
                    (SrvKind::Structured(stride), _) => TextureKind::StructuredBuffer { stride },
                    (_, d) => typed_kind(d),
                },
                depth: res.depth.contains(&register),
                component: component(srv.comp),
            })
            .collect(),
        samplers: res
            .samplers
            .iter()
            .map(|(&register, &comparison)| SamplerBinding {
                register,
                slot: register,
                comparison,
            })
            .collect(),
        uavs: res
            .uavs
            .iter()
            .map(|(&register, kind)| match *kind {
                UavKind::Typed { dim, comp } => UavBinding {
                    register,
                    slot: UAV_TEXTURE_SLOT_BASE + register,
                    kind: typed_kind(dim),
                    component: component(comp),
                    access: res.uav_access(register),
                },
                UavKind::Raw | UavKind::Structured(_) => UavBinding {
                    register,
                    slot: UAV_BUFFER_SLOT_BASE + register,
                    kind: match *kind {
                        UavKind::Structured(stride) => TextureKind::StructuredBuffer { stride },
                        _ => TextureKind::RawBuffer,
                    },
                    component: ComponentType::Uint,
                    access: UavAccess::ReadWrite,
                },
            })
            .collect(),
        uav_sizes_slot: (res
            .uavs
            .values()
            .any(|k| !matches!(k, UavKind::Typed { .. }))
            || !res.srv_buffers.is_empty()
            || res.loop_hits)
            .then_some(UAV_SIZES_SLOT),
        loop_hits: res.loop_hits,
        srv_buffers: res
            .srv_buffers
            .iter()
            .map(|(&register, &slot)| SrvBufferBinding { register, slot })
            .collect(),
        uav_counters: res
            .uav_counters
            .iter()
            .filter(|&&n| n < 8)
            .fold(0, |m, &n| m | 1 << n),
        sample_pairs: res.sample_pairs.iter().copied().collect(),
    }
}

fn component(comp: &str) -> ComponentType {
    match comp {
        "uint" => ComponentType::Uint,
        "int" => ComponentType::Sint,
        _ => ComponentType::Float,
    }
}

fn typed_kind(d: u32) -> TextureKind {
    use resource::dim;
    match d {
        dim::BUFFER => TextureKind::Buffer,
        dim::TEX1D => TextureKind::Texture1D,
        dim::TEX1DARRAY => TextureKind::Texture1DArray,
        dim::TEX2D => TextureKind::Texture2D,
        dim::TEX2DARRAY => TextureKind::Texture2DArray,
        dim::TEX2DMS => TextureKind::Texture2DMS,
        dim::TEX2DMSARRAY => TextureKind::Texture2DMSArray,
        dim::TEX3D => TextureKind::Texture3D,
        dim::CUBE => TextureKind::TextureCube,
        _ => TextureKind::TextureCubeArray, // validated at declaration
    }
}

/// A structure stride: a nonzero multiple of 4, at most 2048 bytes (D3D11).
fn stride(s: Option<u32>) -> Result<u32> {
    match s {
        Some(s) if s > 0 && s % 4 == 0 && s <= 2048 => Ok(s),
        s => Err(TranslateError::Malformed(format!("structure stride {s:?}"))),
    }
}

/// The SM5 double-precision opcodes.
fn is_double(n: &str) -> bool {
    matches!(
        n,
        "dadd"
            | "dmax"
            | "dmin"
            | "dmul"
            | "deq"
            | "dge"
            | "dlt"
            | "dne"
            | "dmov"
            | "dmovc"
            | "dtof"
            | "ftod"
            | "ddiv"
            | "dfma"
            | "drcp"
            | "dtoi"
            | "dtou"
            | "itod"
            | "utod"
    )
}

/// Loop iterations one thread may run in all, across every loop of its function, when
/// `VMMATE_SHADER_LOOP_BUDGET` is unset: 4,194,304. Far above any real shader's
/// loops (a screen-space ray march or a light list is hundreds to thousands per thread; work a
/// real engine runs in one thread is far smaller still, since D3D's own 2 s TDR kills a thread
/// that loops long), and a spinning thread spends it in about a tenth of a second (a cached load
/// and a compare per iteration), far below what macOS tolerates before it starts GPU recovery
/// (the 25 Nov AGX firmware panic).
pub const LOOP_BUDGET_DEFAULT: u32 = 1 << 22;

/// The per-thread loop budget translated shaders get (shared by vmmate-dxil): every
/// loop head spends one iteration of it, and once it is spent every loop exits at its next
/// head, so no thread of an app's shader can keep the GPU busy without bound (a spin-wait on a
/// value another threadgroup never makes visible, a mistranslated exit). `VMMATE_SHADER_LOOP_BUDGET`,
/// read once: a number of iterations, `0` the kill switch (no budget, the MSL
/// of before); unset or unparsable: [`LOOP_BUDGET_DEFAULT`]. Caches of translated MSL must key
/// on it (vmmate-gpu's disk cache options do).
pub fn loop_budget() -> u32 {
    static B: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        std::env::var("VMMATE_SHADER_LOOP_BUDGET")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(LOOP_BUDGET_DEFAULT)
    })
}

/// Word of the UAV sizes table (`[[buffer(UAV_SIZES_SLOT)]]`) where a compute kernel whose loops
/// spend the budget finds the GPU address of its hit word: words 16 and 17, one
/// `device atomic_uint *` (8-byte aligned), past the 16 byte sizes both slot models keep there
/// (raw UAVs and SRV buffers use indexes 0-15).
pub const LOOP_HITS_WORD: u32 = 16;

/// The program-scope type a reporting kernel reads its hit word's address through.
pub const LOOP_HITS_TYPE: &str = "struct VmmLoopHits {\n    device atomic_uint *word;\n};\n\n";

/// The statement a loop head starts with under budget `budget` (None: no budget): leave the
/// loop once the thread's budget is spent, else spend one. Every loop runs it first, so an
/// enclosing loop leaves at its own next head too.
///
/// `report` (compute kernels, where spin-waits live): the first time a thread finds its budget
/// spent it adds 1 to its kernel's hit word (`vmm_lh`, [`loop_budget_decl`]) with one relaxed
/// atomic, so the executor can say which shader ran short. Vertex, pixel, geometry and
/// tessellation functions keep the budget without a report: they have no sizes table in every
/// binding model, and the executor reads hit words for compute dispatches only.
pub fn loop_budget_head(budget: u32, report: bool) -> Option<&'static str> {
    (budget != 0).then_some(if report {
        "if (vmm_spin == 0u) { if (!vmm_spin_hit) { vmm_spin_hit = true; atomic_fetch_add_explicit(vmm_lh.word, 1u, memory_order_relaxed); } break; } vmm_spin -= 1u;"
    } else {
        "if (vmm_spin == 0u) { break; } vmm_spin -= 1u;"
    })
}

/// The head of a loop whose body holds a thread group barrier:
/// the same as [`loop_budget_head`] but it spends `vmm_spin_g`, a second counter only such loops
/// spend. HLSL requires a group barrier in uniform control flow, so every thread of the group
/// runs these loops the same number of times and `vmm_spin_g` holds the same value in all of
/// them: they run out at the same head and leave together. The per-thread `vmm_spin` would not
/// do: threads that spent different amounts in earlier divergent loops would run out at
/// different heads, the early leavers would skip the barrier and the rest would wait at it for
/// ever (a deadlock instead of a spin; UE5's persistent-thread culling has this shape).
pub fn loop_budget_group_head(budget: u32, report: bool) -> Option<&'static str> {
    (budget != 0).then_some(if report {
        "if (vmm_spin_g == 0u) { if (!vmm_spin_hit) { vmm_spin_hit = true; atomic_fetch_add_explicit(vmm_lh.word, 1u, memory_order_relaxed); } break; } vmm_spin_g -= 1u;"
    } else {
        "if (vmm_spin_g == 0u) { break; } vmm_spin_g -= 1u;"
    })
}

/// The declaration of the group-uniform counter ([`loop_budget_group_head`]), on the line after
/// [`loop_budget_decl`]'s.
pub fn loop_budget_group_decl(budget: u32) -> String {
    format!("uint vmm_spin_g = {budget}u;")
}

/// The `loop` instructions (by token offset) whose body, nested loops included, holds a thread
/// group sync (`sync` with the _t flag): their heads spend [`loop_budget_group_head`].
fn group_sync_loops(instrs: &[Instruction]) -> std::collections::HashSet<usize> {
    let mut open = Vec::new();
    let mut found = std::collections::HashSet::new();
    for i in instrs {
        match i.op.name {
            "loop" => open.push(i.at),
            "endloop" => {
                open.pop();
            }
            "sync" if i.controls & 1 != 0 => found.extend(open.iter().copied()),
            _ => {}
        }
    }
    found
}

/// The declaration of the budget counter at the top of a function whose loops spend it, on one
/// line. `table`: a reporting function's UAV sizes table (its `constant uint *` parameter),
/// where it also finds its hit word ([`LOOP_HITS_WORD`], [`LOOP_HITS_TYPE`]).
pub fn loop_budget_decl(budget: u32, table: Option<&str>) -> String {
    match table {
        None => format!("uint vmm_spin = {budget}u;"),
        Some(t) => format!(
            "uint vmm_spin = {budget}u; bool vmm_spin_hit = false; constant VmmLoopHits &vmm_lh = *(constant VmmLoopHits *)({t} + {LOOP_HITS_WORD}u);"
        ),
    }
}

/// Whether translated shaders honour HLSL `globallycoherent` (shared by
/// vmmate-dxil): such a UAV is declared device-coherent (MSL 3.2, [`COHERENT_BUFFER`] /
/// [`COHERENT_TEXTURE`]), so its loads and stores reach memory every threadgroup sees
/// instead of the threadgroup-coherent L1 Metal's device memory has by default: a spin-wait on
/// a flag another threadgroup writes then sees the write. `VMMATE_SHADER_COHERENT`,
/// read once: `0` is the kill switch (plain device memory, the MSL of before);
/// anything else or unset: on. Caches of translated MSL must key on it (vmmate-gpu's disk
/// cache options do).
pub fn coherent() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("VMMATE_SHADER_COHERENT");
        !matches!(v, Ok(v) if v.trim() == "0")
    })
}

/// The qualifier a device-coherent buffer pointer starts with (`coherent(device) device uint *`,
/// MSL 3.2: vmmate-metal compiles such a library as 3.2).
pub const COHERENT_BUFFER: &str = "coherent(device) ";

/// The template argument after the access of a device-coherent texture (MSL 3.2).
pub const COHERENT_TEXTURE: &str = "memory_coherence::memory_coherence_device";

/// Translation options (variants of one shader's MSL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Options {
    /// Vertex shaders: also write `[[point_size]]` = 1 (D3D point lists rasterize
    /// 1-pixel points; Metal leaves the size undefined unless the vertex function writes
    /// it). Only pipelines drawing points need it, and writing it costs every other draw,
    /// so it is a separate variant the executor picks by topology.
    pub point_size: bool,
    /// Pixel shaders: AND the sample coverage with this mask (D3D11's OMSetBlendState
    /// SampleMask; Metal pipelines have none). The shader's own SV_Coverage output, if
    /// any, is masked; otherwise a `[[sample_mask]]` output is added. Only pipelines with
    /// a mask that clears covered samples need the variant.
    pub sample_mask: Option<u32>,
    /// Pixel shaders: dual-source blending (a blend state using SRC1 factors on render
    /// target 0): SV_Target1 is the second source of attachment 0 (`[[color(0),
    /// index(1)]]`), as D3D defines it, instead of attachment 1.
    pub dual_source: bool,
    /// Pixel shaders: bit n set = SV_Target n's alpha is also written to its red lane. The
    /// render target is an A8_UNORM view the executor stores as R8_UNORM (Metal cannot
    /// render to A8Unorm), so the attachment keeps only red; alpha stays in .w for
    /// SRC_ALPHA blend factors. Ignored for dual-source blending's second source.
    pub alpha_to_red: u8,
    /// Pixel shaders: omit `[[depth(...)]]` and its store from `StageOut`/`finish()`
    /// (D3D11 ignores SV_Depth* when no depth-stencil view is bound, while classic Metal
    /// rejects a fragment function with `[[depth(...)]]` when `depthAttachmentPixelFormat`
    /// is Invalid). Colour, discard, coverage, stencil and UAV side effects still run.
    pub drop_depth: bool,
    /// Vertex shaders: the data class the input layout feeds attribute `n` with, when it
    /// differs from the shader's declared type (D3D hands the shader the 32-bit values'
    /// bits: a `R8G8B8A8_UINT` element read as `int4`, a float element read as `int`). The
    /// stage-in field is declared with the layout's type; the register keeps its bits.
    pub input_types: [Option<ComponentType>; MAX_VERTEX_ATTRIBUTES as usize],
    /// Vertex shaders: add `float` at buffer([`ZBIAS_SLOT`]) to the position's NDC depth
    /// (z += bias * w): D3D's constant depth bias for UNORM depth formats Metal stores as
    /// float (D24), whose constant bias Metal scales by each primitive's exponent instead.
    pub z_bias: bool,
    /// Vertex and pixel shaders: read the SRV textures through one texture record at
    /// buffer([`TEXTURE_RECORD_SLOT`]) instead of `[[texture(n)]]` parameters (the
    /// executor's `VMMATE_GPU_RECORDS`, docs/designs/metal4-encoding.md section 10). Applies
    /// only where [`texture_records_apply`] says so; otherwise the slot layout is kept.
    pub texture_records: bool,
    /// Translate imm_atomic_alloc / imm_atomic_consume through the UAVs' hidden counters
    /// (`ShaderResources::uav_counters`; the executor's `VMMATE_DXBC_NEXT`). Off: such
    /// shaders are refused as before.
    pub append_consume: bool,
    /// Codegen optimisations (block CG1, docs/designs/msl-codegen.md; the executor's
    /// `VMMATE_MSL_OPT*`). Vertex, pixel and compute functions only; empty: today's MSL.
    pub msl: MslOpt,
}

/// The codegen optimisations of block CG1 (docs/designs/msl-codegen.md), a bit set shared by
/// vmmate-dxbc and vmmate-dxil. Every one keeps D3D's results bit for bit; each has its own
/// switch so it can be A/B'd alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MslOpt(pub u8);

impl MslOpt {
    /// Constant buffers of a declared size as references to sized structs (preloadable).
    pub const CB: u8 = 1;
    /// DXBC raw / structured SRVs of pixel and compute shaders as device buffers.
    pub const SRVBUF: u8 = 2;
    /// DXBC multi-word raw / structured accesses as one packed vector access.
    pub const WIDE: u8 = 4;
    /// Bounds-checked reads without a branch around the fetch (block G1; SPECLOAD of
    /// the audit): `ld`, typed UAV reads and raw / structured / TGSM word loads read at
    /// an address clamped into the resource and select D3D's out-of-range zero, and `ld` reads
    /// its texture's sizes once at the body's top. Exact.
    pub const SPECLOAD: u8 = 8;
    /// Texture `ld` reads at its raw coordinates and `ftou`/`ftoi` use the hardware
    /// conversion, because the GPU already gives D3D's results: an out-of-range read returns 0
    /// in the format's components and the default in missing ones, and a conversion maps NaN to
    /// 0 and saturates. Only the executor's self-test (vmmate-gpu
    /// `selftest::hwld`) makes it effective; translations made elsewhere get it only when asked.
    pub const HWLD: u8 = 16;
    pub const ALL: MslOpt =
        MslOpt(Self::CB | Self::SRVBUF | Self::WIDE | Self::SPECLOAD | Self::HWLD);
    /// The master switch: `1` turns on every optimisation its own switch does not turn off.
    pub const MASTER: &'static str = "VMMATE_MSL_OPT";
    /// Each optimisation's own switch (`1` on, `0` off; unset follows [`Self::MASTER`]).
    pub const SWITCHES: [(&'static str, u8); 5] = [
        ("VMMATE_MSL_OPT_CB", Self::CB),
        ("VMMATE_MSL_OPT_SRVBUF", Self::SRVBUF),
        ("VMMATE_MSL_OPT_WIDE", Self::WIDE),
        ("VMMATE_MSL_OPT_SPECLOAD", Self::SPECLOAD),
        ("VMMATE_MSL_OPT_HWLD", Self::HWLD),
    ];

    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    /// The set the switches select, `var` reading one (the environment, for the executor).
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> MslOpt {
        let val = |k: &str| var(k).map(|v| v.trim().to_string());
        let master = val(Self::MASTER).as_deref() != Some("0");
        let bits = Self::SWITCHES
            .iter()
            .filter(|(k, _)| match val(k).as_deref() {
                Some("1") => true,
                Some("0") => false,
                _ => master,
            })
            .fold(0, |m, (_, b)| m | b);
        MslOpt(bits)
    }
}

/// Buffer slot of the texture record (constant buffer slot 13's: a shader reading cb13
/// keeps the slot layout).
pub const TEXTURE_RECORD_SLOT: u32 = bindidx::TEXTURE_RECORD;

/// Whether a shader of `kind` with `res` reads its textures through a texture record when
/// [`Options::texture_records`] is set: a vertex or pixel shader that declares at least one
/// SRV texture and does not read cb13 (the record's buffer slot). The record holds one
/// 8-byte `MTLResourceID` per declared texture, in ascending register order
/// (`res.textures` order).
pub fn texture_records_apply(kind: ShaderKind, res: &ShaderResources) -> bool {
    matches!(kind, ShaderKind::Vertex | ShaderKind::Pixel)
        && !res.textures.is_empty()
        && res.cbuffer_mask() & (1 << 13) == 0
}

/// Vertex-stage buffer slot of the [`Options::z_bias`] value (above the constant buffers;
/// slot 30 is only used by fragment/compute UAV sizes).
pub const ZBIAS_SLOT: u32 = bindidx::ZBIAS;

/// Translate DXBC bytecode to MSL with default [`Options`]. The entry point is `vs_main`
/// or `ps_main`.
pub fn translate(bytes: &[u8]) -> Result<Translated> {
    translate_with(bytes, Options::default())
}

/// The parsed pieces every translation starts from: signatures and decoded instructions.
pub(crate) struct Front {
    kind: ShaderKind,
    ins_sig: Vec<SigElement>,
    outs_sig: Vec<SigElement>,
    instrs: Vec<Instruction>,
}

impl Front {
    fn parse(c: &Container<'_>, kind: ShaderKind) -> Result<Front> {
        let prog = c
            .program()
            .ok_or_else(|| TranslateError::Container("no program chunk".into()))?;
        let compute = kind == ShaderKind::Compute;
        // compute shaders have no stage I/O (their signature chunks may be absent)
        let sig = |r: std::result::Result<Vec<SigElement>, crate::DxbcError>| match r {
            Err(crate::DxbcError::MissingChunk(_)) if compute => Ok(Vec::new()),
            Ok(s) if compute && !s.is_empty() => Err(TranslateError::Malformed(
                "compute shader with a non-empty signature".into(),
            )),
            r => r.map_err(|e| TranslateError::Container(e.to_string())),
        };
        let ins_sig = sig(c.input_signature())?;
        let outs_sig = sig(c.output_signature())?;
        let instrs =
            crate::program::decode(prog).map_err(|e| TranslateError::Malformed(e.to_string()))?;

        // D3D11 register limits (also what keeps the generated arrays and slots sane)
        for (e, what) in ins_sig
            .iter()
            .map(|e| (e, "input"))
            .chain(outs_sig.iter().map(|e| (e, "output")))
        {
            // only the scalar pixel outputs (depth, coverage, stencil) have no register
            let scalar = what == "output"
                && kind == ShaderKind::Pixel
                && e.semantic.to_ascii_lowercase().starts_with("sv_")
                && !e.semantic.eq_ignore_ascii_case("sv_target");
            // ... and a geometry shader's SV_PrimitiveID input (vPrim, no v# register)
            let prim_id = what == "input" && kind == ShaderKind::Geometry && e.system_value == 7;
            if e.register >= MAX_IO_REGISTERS && !((scalar || prim_id) && e.register == 0xffff_ffff)
            {
                return Err(TranslateError::Malformed(format!(
                    "{what} signature register {}",
                    e.register
                )));
            }
        }
        Ok(Front {
            kind,
            ins_sig,
            outs_sig,
            instrs,
        })
    }

    /// A generator over these signatures with the declarations scanned.
    fn gen_for(&self, opts: Options) -> Result<Gen<'_>> {
        self.gen_with(opts, None, false)
    }

    /// [`Front::gen_for`] for the slot model (`root` None) or the root binding model, of an
    /// SM 5.0 or (`sm51`, root model only) SM 5.1 program.
    fn gen_with(
        &self,
        opts: Options,
        root: Option<root::RootLayout>,
        sm51: bool,
    ) -> Result<Gen<'_>> {
        let rooted = root.is_some();
        // D3D11.1 / D3D12 UAV registers (the root model reads them from heap records)
        let max_uavs = if rooted { ROOT_MAX_UAVS } else { MAX_UAVS };
        let compute = self.kind == ShaderKind::Compute;
        let (ins_sig, outs_sig, instrs) = (&self.ins_sig, &self.outs_sig, &self.instrs);
        let header_kind = self.kind;
        let regs = |sig: &[SigElement]| {
            sig.iter()
                .filter(|e| e.register < MAX_IO_REGISTERS)
                .map(|e| e.register + 1)
                .max()
                .unwrap_or(0)
                .max(1)
        };
        let mut g = Gen {
            kind: header_kind,
            res: Resources::default(),
            out: String::new(),
            indent: 1,
            ins_sig,
            outs_sig,
            returned: false,
            ret: String::new(),
            nin: regs(ins_sig),
            nout: regs(outs_sig),
            flow: Vec::new(),
            opts,
            gs_verts: 0,
            uses_spin: false,
            uses_spin_g: false,
            group_loops: group_sync_loops(instrs),
            tess: None,
            dims: Default::default(),
            root,
            root_parts: None,
            sm51,
            ranges: Default::default(),
            cb_checked: Default::default(),
        };
        let malformed = |m: String| TranslateError::Malformed(m);
        let limit = |what: &str, v: u32, max: u32| {
            if v > max {
                Err(TranslateError::Malformed(format!(
                    "{what} {v} exceeds {max}"
                )))
            } else {
                Ok(v)
            }
        };
        for i in instrs {
            let decl_reg = || -> Result<u32> {
                let o = i
                    .operands
                    .first()
                    .ok_or_else(|| malformed(format!("{} without operand", i.op.name)))?;
                Gen::reg_index(o, 0)
            };
            if let Some(class) = decl_class(i.op.name) {
                let id = decl_reg()?;
                let range = if sm51 {
                    let o = &i.operands[0];
                    let (lower, upper) = (Gen::reg_index(o, 1)?, Gen::reg_index(o, 2)?);
                    let space = *i
                        .raw
                        .last()
                        .ok_or_else(|| malformed(format!("{} without a space", i.op.name)))?;
                    if upper < lower {
                        return Err(malformed(format!("{} range {lower}..{upper}", i.op.name)));
                    }
                    (lower, upper, space)
                } else {
                    (id, id, 0)
                };
                if g.ranges.insert((class as u8, id), range).is_some() && rooted {
                    return Err(malformed(format!("{} id {id} declared twice", i.op.name)));
                }
            }
            match i.op.name {
                "sample_c" | "sample_c_lz" | "gather4_c" | "gather4_po_c" => {
                    let t = if i.op.name == "gather4_po_c" { 3 } else { 2 };
                    if let Some(o) = i.operands.get(t) {
                        g.res.depth.insert(Gen::reg_index(o, 0)?);
                    }
                }
                "dcl_temps" => {
                    g.res.temps = limit("dcl_temps", i.raw.first().copied().unwrap_or(0), 4096)?
                }
                "dcl_indexable_temp" => {
                    let (Some(&n), Some(&size)) = (i.raw.first(), i.raw.get(1)) else {
                        return Err(malformed("dcl_indexable_temp without size".into()));
                    };
                    let total: u32 = g.res.indexable.iter().map(|x| x.1).sum();
                    limit(
                        "indexable temp size",
                        total + limit("x#", size, 4096)?,
                        4096,
                    )?;
                    if g.res.indexable.iter().any(|x| x.0 == n) {
                        return Err(malformed(format!("x{n} declared twice")));
                    }
                    g.res.indexable.push((n, size));
                }
                "dcl_constant_buffer" => {
                    let o = &i.operands[0];
                    let n = limit("constant buffer", decl_reg()?, MAX_CBUFFERS - 1)?;
                    let size = match o.indices.get(1) {
                        // SM 5.1: the size (float4s) is the first payload word
                        _ if sm51 => {
                            g.res.cb_sized.insert(n);
                            limit("cb size", i.raw.first().copied().unwrap_or(0), 4096)?
                        }
                        Some(x) if x.rel.is_none() => {
                            g.res.cb_sized.insert(n);
                            limit("cb size", x.imm.min(1 << 20) as u32, 4096)?
                        }
                        _ => 4096,
                    };
                    g.res.cbuffers.insert(n, size);
                }
                "dcl_sampler" => {
                    // D3D10_SB_SAMPLER_MODE: 1 = comparison
                    g.res.samplers.insert(
                        limit("sampler", decl_reg()?, MAX_SAMPLERS - 1)?,
                        i.controls & 0xf == 1,
                    );
                }
                "dcl_resource" => {
                    let dim = i.controls & 0x1f;
                    // D3D10_SB_RESOURCE_RETURN_TYPE of the x component
                    let comp = match i.raw.first().copied().unwrap_or(0x5555) & 0xf {
                        1 | 2 | 5 => "float", // unorm, snorm, float
                        3 => "int",
                        4 => "uint",
                        r => return unsupported(format!("resource return type {r}")),
                    };
                    resource::metal_type(dim, false)?;
                    g.res.textures.insert(
                        limit("texture", decl_reg()?, MAX_TEXTURES - 1)?,
                        resource::Srv {
                            dim,
                            comp,
                            kind: SrvKind::Typed,
                        },
                    );
                }
                "dcl_resource_raw" | "dcl_resource_structured" => {
                    let kind = if i.op.name == "dcl_resource_raw" {
                        SrvKind::Raw
                    } else {
                        SrvKind::Structured(stride(i.raw.first().copied())?)
                    };
                    g.res.textures.insert(
                        limit("texture", decl_reg()?, MAX_TEXTURES - 1)?,
                        resource::Srv {
                            dim: resource::dim::BUFFER,
                            comp: "uint",
                            kind,
                        },
                    );
                }
                "dcl_unordered_access_view_typed"
                | "dcl_unordered_access_view_raw"
                | "dcl_unordered_access_view_structured" => {
                    if header_kind == ShaderKind::Vertex {
                        return unsupported("UAVs in vertex shaders (D3D11.1)");
                    }
                    let n = limit("UAV", decl_reg()?, max_uavs - 1)?;
                    let kind = match i.op.name {
                        "dcl_unordered_access_view_raw" => UavKind::Raw,
                        "dcl_unordered_access_view_structured" => {
                            UavKind::Structured(stride(i.raw.first().copied())?)
                        }
                        _ => {
                            let dim = i.controls & 0x1f;
                            memory::uav_texture_type(dim)?;
                            let comp = match i.raw.first().copied().unwrap_or(0) & 0xf {
                                1 | 2 | 5 => "float",
                                3 => "int",
                                4 => "uint",
                                r => return unsupported(format!("UAV return type {r}")),
                            };
                            UavKind::Typed { dim, comp }
                        }
                    };
                    g.res.uavs.insert(n, kind);
                    if i.controls & memory::UAV_GLOBALLY_COHERENT != 0 && coherent() {
                        g.res.coherent.insert(n);
                    }
                }
                "dcl_thread_group_shared_memory_raw"
                | "dcl_thread_group_shared_memory_structured" => {
                    let n = decl_reg()?;
                    let (bytes, st) = if i.op.name == "dcl_thread_group_shared_memory_raw" {
                        let b = i.raw.first().copied().unwrap_or(0);
                        if b == 0 || b % 4 != 0 {
                            return Err(malformed(format!("dcl_tgsm_raw size {b}")));
                        }
                        (b, 0)
                    } else {
                        let s = stride(i.raw.first().copied())?;
                        let count = i.raw.get(1).copied().unwrap_or(0);
                        (s.saturating_mul(count), s)
                    };
                    let total: u32 = g.res.tgsm.values().map(|t| t.words * 4).sum();
                    limit("TGSM bytes", total.saturating_add(bytes), MAX_TGSM_BYTES)?;
                    if g.res.tgsm.contains_key(&n) {
                        return Err(malformed(format!("g{n} declared twice")));
                    }
                    g.res.tgsm.insert(
                        n,
                        Tgsm {
                            words: bytes / 4,
                            stride: st,
                        },
                    );
                }
                "dcl_thread_group" => {
                    let (Some(&x), Some(&y), Some(&z)) =
                        (i.raw.first(), i.raw.get(1), i.raw.get(2))
                    else {
                        return Err(malformed("dcl_thread_group without sizes".into()));
                    };
                    let in_range =
                        (1..=1024).contains(&x) && (1..=1024).contains(&y) && (1..=64).contains(&z);
                    if !in_range || x * y * z > MAX_THREADS_PER_GROUP {
                        return Err(malformed(format!("thread group {x}x{y}x{z}")));
                    }
                    g.res.thread_group = Some([x, y, z]);
                }
                // D3D10_SB_GLOBAL_FLAG_FORCE_EARLY_DEPTH_STENCIL
                "dcl_global_flags" => g.res.early_depth = i.controls & 4 != 0,
                "ld_uav_typed" => {
                    if let Some(o) = i
                        .operands
                        .get(2)
                        .filter(|o| o.ty == reg::UNORDERED_ACCESS_VIEW)
                    {
                        g.res.uav_reads.insert(Gen::reg_index(o, 0)?);
                    }
                }
                "store_uav_typed" => {
                    if let Some(o) = i
                        .operands
                        .first()
                        .filter(|o| o.ty == reg::UNORDERED_ACCESS_VIEW)
                    {
                        g.res.uav_writes.insert(Gen::reg_index(o, 0)?);
                    }
                }
                // UAV atomics read and write (Metal texture atomics need access::read_write)
                n if n.contains("atomic") => {
                    let t = usize::from(n.starts_with("imm_"));
                    if let Some(o) = i
                        .operands
                        .get(t)
                        .filter(|o| o.ty == reg::UNORDERED_ACCESS_VIEW)
                    {
                        let r = Gen::reg_index(o, 0)?;
                        g.res.uav_reads.insert(r);
                        g.res.uav_writes.insert(r);
                        if matches!(n, "imm_atomic_alloc" | "imm_atomic_consume") {
                            g.res.uav_counters.insert(r);
                        }
                    }
                }
                "dcl_input_ps" | "dcl_input_ps_siv" | "dcl_input_ps_sgv" => {
                    let mode = i.controls & 0xf;
                    // D3D10_SB_INTERPOLATION_MODE
                    let q = match mode {
                        0 | 2 => "",
                        1 => " [[flat]]",
                        3 => " [[centroid_perspective]]",
                        4 => " [[center_no_perspective]]",
                        5 => " [[centroid_no_perspective]]",
                        6 => " [[sample_perspective]]",
                        7 => " [[sample_no_perspective]]",
                        m => return unsupported(format!("interpolation mode {m}")),
                    };
                    g.res.interp.insert(decl_reg()?, q);
                }
                // custom data class 3 = immediate constant buffer (raw = its dwords)
                "customdata" if i.controls == 3 => {
                    limit(
                        "immediate constant buffer words",
                        i.raw.len() as u32,
                        4 * 4096,
                    )?;
                    g.res.icb = i.raw.clone();
                }
                _ => {}
            }
        }
        if compute && g.res.thread_group.is_none() {
            return Err(TranslateError::Malformed(
                "compute shader without dcl_thread_group".into(),
            ));
        }
        if !compute && !g.res.tgsm.is_empty() {
            return Err(TranslateError::Malformed(
                "TGSM outside a compute shader".into(),
            ));
        }
        for &u in g.res.uav_counters.iter().filter(|_| g.opts.append_consume) {
            if !matches!(
                g.res.uavs.get(&u),
                Some(UavKind::Raw | UavKind::Structured(_))
            ) {
                return Err(TranslateError::Malformed(format!(
                    "append/consume counter of u{u}, which is not a raw/structured UAV"
                )));
            }
            // the root model reads counters from heap records: no slot limits
            if rooted {
                continue;
            }
            if u >= 8 {
                return unsupported(format!(
                    "UAV counter of u{u} (counters of u0-u7 only in the slot model)"
                ));
            }
            let slot = UAV_COUNTER_SLOT_BASE + u;
            if matches!(
                g.res.uavs.get(&(slot - UAV_BUFFER_SLOT_BASE)),
                Some(UavKind::Raw | UavKind::Structured(_))
            ) {
                return unsupported(format!(
                    "UAV counter of u{u} and raw UAV u{slot} share buffer({slot}) in the slot model"
                ));
            }
        }
        for (&u, kind) in &g.res.uavs {
            let slot = UAV_TEXTURE_SLOT_BASE + u;
            if !rooted
                && matches!(kind, UavKind::Typed { .. })
                && g.res.textures.contains_key(&slot)
            {
                return unsupported(format!(
                    "t{slot} and typed UAV u{u} share Metal texture({slot})"
                ));
            }
        }
        for t in &g.res.depth {
            let ok =
                g.res.textures.get(t).is_some_and(|s| {
                    s.comp == "float" && resource::metal_type(s.dim, true).is_ok()
                });
            if !ok {
                return unsupported(format!(
                    "comparison sampling of t{t} (needs a float 1D/2D (array) or cube (array) texture)"
                ));
            }
        }
        Ok(g)
    }
}

/// `MslOpt::SRVBUF`: a buffer slot below the constant buffers for each raw / structured SRV,
/// in register order, past the raw UAVs' and counters' slots (pixel and compute stages have no
/// vertex buffers there). SRVs beyond the free slots stay texture buffers.
fn srv_buffer_slots(res: &Resources, counters: bool) -> std::collections::BTreeMap<u32, u32> {
    let mut taken = 0u32;
    for (&u, k) in &res.uavs {
        if !matches!(k, UavKind::Typed { .. }) {
            taken |= 1 << (UAV_BUFFER_SLOT_BASE + u);
        }
    }
    for &u in res.uav_counters.iter().filter(|_| counters) {
        taken |= 1 << (memory::UAV_COUNTER_SLOT_BASE + u);
    }
    let mut out = std::collections::BTreeMap::new();
    for (&n, srv) in &res.textures {
        if srv.kind == SrvKind::Typed {
            continue;
        }
        let free = !taken & ((1 << CBUFFER_SLOT_BASE) - 1);
        if free == 0 {
            break;
        }
        let slot = free.trailing_zeros();
        taken |= 1 << slot;
        out.insert(n, slot);
    }
    out
}

/// The declaration kinds and their resource classes.
fn decl_class(name: &str) -> Option<root::ResClass> {
    Some(match name {
        "dcl_constant_buffer" => root::ResClass::Cbv,
        "dcl_sampler" => root::ResClass::Sampler,
        "dcl_resource" | "dcl_resource_raw" | "dcl_resource_structured" => root::ResClass::Srv,
        "dcl_unordered_access_view_typed"
        | "dcl_unordered_access_view_raw"
        | "dcl_unordered_access_view_structured" => root::ResClass::Uav,
        _ => return None,
    })
}

/// UAV registers of the root binding model (D3D12's 64 for SM 5.0 / 5.1).
pub const ROOT_MAX_UAVS: u32 = 64;

/// Translate DXBC bytecode to MSL.
pub fn translate_with(bytes: &[u8], opts: Options) -> Result<Translated> {
    let (c, kind, _) = parse_program(bytes)?;
    let front = Front::parse(&c, kind)?;
    let mut g = front.gen_for(opts)?;
    g.res.cb_refs = opts.msl.has(MslOpt::CB);
    if opts.msl.has(MslOpt::SRVBUF) && matches!(kind, ShaderKind::Pixel | ShaderKind::Compute) {
        g.res.srv_buffers = srv_buffer_slots(&g.res, opts.append_consume);
    }
    emit(&front, g)
}

/// Translate SM 5.0 / 5.1 DXBC to MSL with the D3D12 root binding model of `layout`: the
/// contract of vmmate-dxil's `Binding::Root` (vmmate-dxil `msl/root.rs`; indices in
/// [`bindidx`]). Every resource is reached through the root arguments at
/// `buffer(layout.arg_buffer_index)` and the `VmmHeaps` record at
/// `buffer(layout.heaps_index)`: root constants and root CBV / SRV / UAV addresses (no bounds
/// check), descriptor tables as a heap index (record `root + offset`, clamped into the heap:
/// an index past `res_count` / `smp_count` reads record 0). Static samplers are `constexpr
/// sampler`s where MSL can express them (`root::constexpr_sampler`), else
/// `[[sampler(slot)]]` ([`RootBindings::sampler_slots`]). Raw / structured SRVs and UAVs are
/// device buffers bounds-checked against their record's size; typed buffers and textures use
/// the record's `MTLResourceID`; UAV counters the record's counter address.
///
/// Vertex, pixel and compute shaders only (geometry and tessellation lists replay). SM 5.1:
/// register spaces and single resources; resource arrays (a declared range of more than one
/// register) are refused (`Unsupported`). `Translated::resources` lists only
/// `sample_pairs`, as (texture register, sampler register) of their declarations' lower
/// bounds (spaces not reported; no slots in this model); `opts.texture_records` and `MslOpt::CB` do not
/// apply.
pub fn translate_root(
    bytes: &[u8],
    opts: Options,
    layout: &root::RootLayout,
) -> Result<(Translated, RootBindings)> {
    let (c, kind, version) = parse_program(bytes)?;
    if version > (5, 1) {
        return unsupported(format!("shader model {}.{}", version.0, version.1));
    }
    let opts = Options {
        texture_records: false,
        msl: MslOpt(opts.msl.0 & !MslOpt::CB),
        ..opts
    };
    let front = Front::parse(&c, kind)?;
    let mut g = front.gen_with(opts, Some(layout.clone()), version == (5, 1))?;
    if g.sm51 {
        g.check_sm51_operands(&front.instrs)?;
    }
    let bindings = g.prepare_root()?;
    let ranges = g.ranges.clone();
    let mut t = emit(&front, g)?;
    // SM 5.1 pairs name range ids: report their declarations' lower registers
    let reg = |c: root::ResClass, id: u32| ranges.get(&(c as u8, id)).map_or(id, |r| r.0);
    let mut sample_pairs: Vec<(u32, u32)> = t
        .resources
        .sample_pairs
        .iter()
        .map(|&(t, s)| (reg(root::ResClass::Srv, t), reg(root::ResClass::Sampler, s)))
        .collect();
    sample_pairs.sort_unstable();
    sample_pairs.dedup();
    t.resources = ShaderResources {
        sample_pairs,
        ..Default::default()
    };
    Ok((t, bindings))
}

pub use rootbind::RootBindings;

/// The container, kind and (major, minor) version of a vertex, pixel or compute program.
fn parse_program(bytes: &[u8]) -> Result<(Container<'_>, ShaderKind, (u32, u32))> {
    let c = Container::parse(bytes).map_err(|e| TranslateError::Container(e.to_string()))?;
    let prog = c
        .program()
        .ok_or_else(|| TranslateError::Container("no program chunk".into()))?;
    let header = program_header(prog)
        .ok_or_else(|| TranslateError::Container("bad program header".into()))?;
    match header.kind {
        ShaderKind::Vertex | ShaderKind::Pixel | ShaderKind::Compute => {}
        ShaderKind::Geometry => {
            return unsupported(
                "geometry shaders outside a draw (they run as Metal mesh functions: gs::translate_gs_mesh)",
            );
        }
        ShaderKind::Hull | ShaderKind::Domain => {
            return unsupported(format!(
                "{:?} shaders (D3D tessellation maps to Metal post-tessellation vertex functions plus a compute pass; not implemented)",
                header.kind
            ));
        }
        k => return unsupported(format!("{k:?} shaders")),
    }
    Ok((c, header.kind, (header.major, header.minor)))
}

/// Translate the instructions with a prepared generator and assemble the function.
fn emit(front: &Front, mut g: Gen<'_>) -> Result<Translated> {
    let io = plan_io(&g)?;
    g.ret = if io.out_fields.is_empty() {
        "return;".into()
    } else {
        "return finish(o, o_s);".into()
    };
    if g.opts.z_bias && !io.out_fields.is_empty() {
        g.ret = "return finish(o, o_s, vmm_zbias);".into();
    }
    for i in &front.instrs {
        g.instruction(i)?;
    }
    if let Some(f) = g.flow.last() {
        return Err(TranslateError::Malformed(format!("unterminated {f}")));
    }
    let body = g.take_body();
    Ok(Translated {
        specload: g.opts.msl.has(MslOpt::SPECLOAD),
        hwld: g.opts.msl.has(MslOpt::HWLD),
        kind: front.kind,
        entry: match front.kind {
            ShaderKind::Vertex => "vs_main",
            ShaderKind::Compute => "cs_main",
            _ => "ps_main",
        },
        threads_per_group: g.res.thread_group,
        source: assemble(&g, &io, &body),
        vertex_inputs: io
            .inputs
            .iter()
            .map(|i| {
                let ct = match i.component {
                    ComponentType::Uint => 1,
                    ComponentType::Sint => 2,
                    ComponentType::Float => 3,
                };
                (i.semantic.clone(), i.semantic_index, i.attribute, ct)
            })
            .collect(),
        writes_layer: io.layer,
        writes_depth: io.writes_depth,
        color_outputs: if front.kind == ShaderKind::Pixel {
            front
                .outs_sig
                .iter()
                .filter(|e| e.semantic.eq_ignore_ascii_case("sv_target") && e.semantic_index < 8)
                .fold(0, |m, e| m | 1 << e.semantic_index)
        } else {
            0
        },
        inputs: io.inputs,
        resources: shader_resources(&g.res),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_translation_report() {
        let corpus = crate::tests::corpus();
        let mut ok = 0;
        let mut errors = std::collections::BTreeMap::<String, usize>::new();
        for (_, bytes) in &corpus {
            let Ok(c) = Container::parse(bytes) else {
                continue;
            };
            if c.program().is_none() {
                continue;
            }
            match translate(bytes) {
                Ok(_) => ok += 1,
                Err(e) => *errors.entry(e.to_string()).or_default() += 1,
            }
        }
        eprintln!("translated {ok}; errors: {errors:?}");
        assert!(errors.is_empty(), "untranslatable shaders: {errors:?}");
    }
}
