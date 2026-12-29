//! Shader resources: declarations per binding model, handle resolution, and the dx.op resource
//! operations (sample / load / store / gather / atomics / queries / constant buffers).
//!
//! Binding models:
//! - [`Binding::Slots`] (D3D11 slots, vmmate-dxbc's contract; space 0 only):
//!   - typed SRV t# (textures, typed buffers) at `[[texture(#)]]`; 1D textures are declared
//!     2D (bind MTLTextureType2D with height 1); textures any comparison op uses are depth
//!     textures (bind a depth-format texture and a comparison sampler);
//!   - raw / structured SRV t# as `texture_buffer<uint>` at `[[texture(#)]]` (bind an R32Uint
//!     texture-buffer view over the buffer, width = bytes / 4);
//!   - typed UAV u# textures at `[[texture(UAV_TEXTURE_SLOT_BASE + #)]]`;
//!   - raw / structured UAV u# as `device uint *` at `[[buffer(UAV_BUFFER_SLOT_BASE + #)]]`
//!     with byte sizes at `[[buffer(UAV_SIZES_SLOT)]]` (entry # = size of u#);
//!   - CBV b# as `constant uint4 *` at `[[buffer(CBUFFER_SLOT_BASE + #)]]`
//!     ([`super::CbBinding::bytes`]: bind at least that many bytes);
//!   - sampler s# at `[[sampler(#)]]`;
//!   - resource arrays (`Texture2D t[4] : register(t2)`) as `array<T, N>` at the first slot.
//! - [`Binding::Root`] (D3D12 root signature + descriptor heaps on argument buffers; agreed
//!   with d3d12-p1, docs/designs/dxil.md "Binding model").
//!
//! D3D's out-of-bounds rules hold: texel and buffer loads out of range return 0, stores and
//! atomics out of range are dropped (atomics return 0).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use vmmate_dxbc::msl::{
    CBUFFER_SLOT_BASE, COHERENT_BUFFER, COHERENT_TEXTURE, MAX_CBUFFERS, MAX_SAMPLERS, MAX_UAVS,
    TEXTURE_RECORD_SLOT, UAV_BUFFER_SLOT_BASE, UAV_SIZES_SLOT, UAV_TEXTURE_SLOT_BASE,
};

use super::{Gen, MslOpt, Result, argv, malformed, unsupported};

/// DXIL SRVs stay below the typed UAVs' texture slots (the D3D12 layout's compact mode
/// places at most `MAX_SHADER_SRV` = 112 of them); DXBC allows t0-t127 when the shader's
/// typed UAVs do not collide (vmmate-dxbc `MAX_TEXTURES`).
const MAX_TEXTURES: u32 = UAV_TEXTURE_SLOT_BASE;
use crate::Error;
use crate::container::ShaderKind;
use crate::ir::{Inst, Type, ValueId};
use crate::meta::{ResClass, ResKind, Resource, comp};
use crate::ops;

/// The binding model.
#[derive(Debug, Clone, Default)]
pub enum Binding {
    /// D3D11 slots (space 0), as vmmate-dxbc binds.
    #[default]
    Slots,
    /// D3D12 root signature layout on Metal argument buffers.
    Root(RootLayout),
    /// The slot model with registers placed by a root signature: each resource binds at the
    /// slot its [`SlotRange`] gives (any register space), as the D3D12 replay on the D3D11
    /// executor lays a root signature out (design d3d12.md 12.3). A resource no range covers
    /// fails the translation. Bindings report the slot as `register` and space 0.
    SlotMap(Vec<SlotRange>),
}

/// Registers `lower..lower + count` of `class` in `space` bind at slots `slot..slot + count`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRange {
    pub class: ResClass,
    pub space: u32,
    pub lower: u32,
    pub count: u32,
    pub slot: u32,
}

/// A [`SlotRange`] whose `slot` has this bit is a *heap range* (d3d12.md 12.19): its registers
/// are read from descriptor heap records, record `base[t] + (register - lower)` of the heap
/// arguments at `[[buffer(HEAP_ARGS_SLOT)]]` for heap table `t = slot & !HEAP_TABLE`, not from
/// slots. Same value as vmmate_gpucmd::slotmap::HEAP_TABLE.
pub const HEAP_TABLE: u32 = 0x8000_0000;
/// Heap tables a stage reads (`VmmHeapArgs::base`).
pub const HEAP_TABLES: u32 = 64;
/// The heap arguments' buffer index: constant buffer slot 13's (`CBUFFER_SLOT_BASE + 13`), so a
/// stage reading heap ranges binds at most 13 constant buffers.
pub const HEAP_ARGS_SLOT: u32 = vmmate_dxbc::msl::bindidx::HEAP_ARGS;
/// `VmmHeapArgs` as the executor writes it: CBV/SRV/UAV records' and sampler records' GPU
/// addresses, their record counts (index `count` is a null record), then `base[HEAP_TABLES]`.
pub const HEAP_ARGS_BYTES: usize = 8 + 8 + 4 + 4 + 4 * HEAP_TABLES as usize;
/// Bytes per heap record (root.rs's record layout).
pub const HEAP_RECORD_BYTES: usize = 32;

/// A pixel shader's rasterizer-ordered view reached through descriptor heap records (a heap
/// range or SM 6.6 `ResourceDescriptorHeap`) when ROVs are ordered (`super::raster_order`):
/// raster order groups go on function arguments here, not on argument-buffer members, so it
/// runs unordered with a log line (caps contract gap; whether Metal takes the attribute on an
/// argument-buffer member is an M-RF1 check).
pub(crate) const ROV_HEAP: &str = "rasterizer-ordered views through descriptor heap records";
/// A ROV array (`RasterizerOrderedTexture2D t[2]`): unordered with a log line (caps gap).
pub(crate) const ROV_ARRAY: &str = "rasterizer-ordered view arrays";

/// The heap range holding `size` registers of `class` from (`space`, `lower`): (heap table,
/// records from the table's base to `lower`, registers the range has from there, `u32::MAX`:
/// unbounded). None: no heap range covers it.
pub fn heap_of(
    map: &[SlotRange],
    class: ResClass,
    space: u32,
    lower: u32,
    size: u32,
) -> Option<(u32, u32, u32)> {
    map.iter().find_map(|e| {
        if e.slot & HEAP_TABLE == 0 || e.class != class || e.space != space {
            return None;
        }
        // (the executor reads `base[HEAP_TABLES]`: an out-of-range table never translates)
        if e.slot & !HEAP_TABLE >= HEAP_TABLES {
            return None;
        }
        let off = lower.checked_sub(e.lower)?;
        let room = if e.count == u32::MAX {
            u32::MAX
        } else {
            e.count.checked_sub(off).filter(|&r| r > 0)?
        };
        if size != u32::MAX && size > room {
            return None;
        }
        Some((e.slot & !HEAP_TABLE, off, room))
    })
}

/// Where the slot model binds `size` registers of `class` from (`space`, `lower`): the first
/// slot and the registers the range has room for from there (`u32::MAX`: no range limit).
/// Without a map, space 0 binds at its registers. None: no range covers the first register,
/// or a bounded resource runs past its range. Heap ranges ([`HEAP_TABLE`]) bind no slots.
pub fn slot_of(
    map: Option<&[SlotRange]>,
    class: ResClass,
    space: u32,
    lower: u32,
    size: u32,
) -> Option<(u32, u32)> {
    let Some(map) = map else {
        return (space == 0).then_some((lower, u32::MAX));
    };
    map.iter().find_map(|e| {
        if e.class != class || e.space != space || e.slot & HEAP_TABLE != 0 {
            return None;
        }
        let off = lower.checked_sub(e.lower)?;
        let room = e.count.checked_sub(off).filter(|&r| r > 0)?;
        if size != u32::MAX && size > room {
            return None;
        }
        Some((e.slot.checked_add(off)?, room))
    })
}

// The root layout types live in vmmate-dxbc (shared with its root binding model);
// re-exported here so `vmmate_dxil::msl::RootLayout` and friends keep their paths.
pub use vmmate_dxbc::msl::root::{RootLayout, RootParam, RootRange, SamplerDesc, StaticSampler};

/// What a resource is bound as (slot model), for the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceBinding {
    pub class: ResClass,
    pub kind: ResKind,
    pub register: u32,
    pub space: u32,
    pub count: u32,
    /// Metal slots the declaration takes from `slot` on: the MSL array's length (an
    /// unbounded or long array is cut at the slot model's room), 1 for a single resource.
    pub slots: u32,
    /// Metal slot (texture / buffer / sampler index by class and kind).
    pub slot: u32,
    /// Declared as a depth texture (comparison sampling).
    pub depth: bool,
    pub read: bool,
    pub write: bool,
    pub atomic: bool,
    /// The structured buffer stride.
    pub stride: u32,
    /// A raw / structured SRV bound as a buffer at `[[buffer(slot)]]` ([`super::Options::
    /// srv_buffers`]): bind the view's bytes there and its byte size (a multiple of 4; 0 for
    /// nothing bound, which reads 0) at index `slot` of the sizes table.
    pub buffer: bool,
    /// A raw / structured UAV whose hidden counter the shader updates (IncrementCounter,
    /// DecrementCounter, Append, Consume): a `device atomic_uint *` at
    /// `[[buffer(UAV_COUNTER_SLOT_BASE + register)]]` (slot models; registers 0-7).
    pub counter: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Usage {
    pub depth: bool,
    pub read: bool,
    pub write: bool,
    pub atomic: bool,
    pub dynamic_cb: bool,
    pub counter: bool,
}

/// A resolved handle.
#[derive(Debug, Clone)]
pub(crate) struct Handle {
    pub class: ResClass,
    pub kind: ResKind,
    /// `meta::comp::*` of typed resources.
    pub comp: u32,
    pub stride: u32,
    /// The resource object expression (texture / sampler / buffer pointer).
    pub expr: String,
    /// Raw / structured UAV buffers: the size in bytes.
    pub size: Option<String>,
    pub depth: bool,
    /// Constant buffers: rows readable without a check (statically indexed reads).
    pub cb_rows: u32,
    /// Root constants (root model): the number of 32-bit values in `expr` (a uint array).
    pub root_constants: Option<u32>,
    /// Heap records (root model): (heap pointer expression, checked index local).
    pub heap: Option<(String, String)>,
}

impl Handle {
    /// The `VmmRecBuf` view of this heap handle's record ("" for a bound handle).
    pub(super) fn heap_rec(&self) -> String {
        self.heap
            .as_ref()
            .map(|(heap, idx)| format!("((device const VmmRecBuf *){heap})[{idx}]"))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Res {
    /// Per (class, list position): usage.
    pub usage: HashMap<(u8, usize), Usage>,
    /// handle value -> (class, list position).
    pub handle_res: HashMap<ValueId, (ResClass, usize)>,
    pub atomic_globals: Vec<ValueId>,
    pub bindings: Vec<ResourceBinding>,
    pub cb_bindings: Vec<super::CbBinding>,
    /// Declared names per (class, position).
    pub names: HashMap<(u8, usize), String>,
    /// Raw / structured SRVs declared as buffers: (class, position) -> buffer slot.
    pub srv_buffer_slots: HashMap<(u8, usize), u32>,
    /// `MslOpt::CB`: constant buffers declared as references to sized structs (read as
    /// `name.v[row]`), and those structs' MSL.
    pub cb_refs: HashSet<(u8, usize)>,
    pub cb_structs: String,
    /// Resources read through heap records (slot maps' heap ranges): (class, position) ->
    /// (heap table, records from the table base to the resource's lower bound, registers).
    pub heap_res: HashMap<(u8, usize), (u32, u32, u32)>,
    /// The shader reads `VmmHeapArgs` at `[[buffer(HEAP_ARGS_SLOT)]]`.
    pub heap_args: bool,
    /// The slot model declared the sizes table `vmm_uav_sizes` at `[[buffer(UAV_SIZES_SLOT)]]`.
    pub uav_sizes: bool,
    /// The SRV textures went into the texture record (`Options::texture_records`).
    pub texture_records: bool,
    /// ... and has UAVs among its heap ranges (it may write through records).
    pub heap_uavs: bool,
    /// SM 6.6 `ResourceDescriptorHeap` / `SamplerDescriptorHeap` indexing (absolute record
    /// indices into the stage's heaps).
    pub dynamic_heap: bool,
    /// A writing op (any dx.op with a handle argument outside `ops::HANDLE_READ_ONLY`: stores,
    /// atomics, counters, sampler feedback, unknown ops) on a handle that may come from
    /// `createHandleFromHeap` (through annotateHandle, phi or select) or from anything the
    /// classification does not recognise (`may_reach_heap`).
    pub dynamic_writes: bool,
}

/// What defines a handle value, for the heap write classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HandleDef {
    /// `createHandleFromHeap` (SM 6.6 dynamic resources).
    Heap,
    /// `createHandle` / `createHandleFromBinding`: a declared resource.
    Bound,
    /// `annotateHandle` of this handle.
    Through(ValueId),
    /// phi incoming values or select arms.
    Merge(Vec<ValueId>),
    /// Anything else (arguments, constants, other ops): assumed to reach the heap.
    Unknown,
}

/// Defs visited before the classification gives up (and assumes a heap handle).
const HANDLE_WALK_CAP: usize = 256;

/// Whether `start` may be a heap view: any def reachable through annotateHandle, phi and
/// select is `Heap` or `Unknown`, or the walk passes `HANDLE_WALK_CAP` defs. Phi cycles end
/// at visited defs.
pub(super) fn may_reach_heap(start: ValueId, mut def: impl FnMut(ValueId) -> HandleDef) -> bool {
    let mut seen = HashSet::new();
    let mut work = vec![start];
    while let Some(v) = work.pop() {
        if !seen.insert(v) {
            continue;
        }
        if seen.len() > HANDLE_WALK_CAP {
            return true;
        }
        match def(v) {
            HandleDef::Heap | HandleDef::Unknown => return true,
            HandleDef::Bound => {}
            HandleDef::Through(s) => work.push(s),
            HandleDef::Merge(vs) => work.extend(vs),
        }
    }
    false
}

/// A UAV declared globallycoherent while `vmmate_dxbc::msl::coherent` is on: declared
/// device-coherent, so its loads and stores are visible across thread groups.
pub(super) fn coherent_uav(r: &Resource) -> bool {
    r.class == ResClass::Uav && r.globally_coherent && vmmate_dxbc::msl::coherent()
}

fn class_key(c: ResClass) -> u8 {
    match c {
        ResClass::Srv => 0,
        ResClass::Uav => 1,
        ResClass::Cbv => 2,
        ResClass::Sampler => 3,
    }
}

/// The MSL scalar of a typed resource's components.
/// The sampler of [`Gen::oob_texel`]: out of range it returns the format's (0, 0, 0, a) default.
const VMM_CLAMP0: &str = "constexpr sampler vmm_clamp0(address::clamp_to_zero, filter::nearest);";

fn tex_scalar(c: u32) -> &'static str {
    match c {
        comp::I32 | comp::I16 | comp::I64 => "int",
        comp::U32 | comp::U16 | comp::U64 | comp::I1 => "uint",
        _ => "float",
    }
}

/// The Metal texel scalar a typed resource is *declared* with: 64-bit typed textures
/// (`comp::U64` / `I64`, marked by meta.rs from the Atomic64Use tag) are `ulong` (Metal's
/// texture atomics on RG32Uint); their loads and stores still move the DXIL (lo, hi) pair
/// ([`is_wide`]). Everything else as [`tex_scalar`].
pub(super) fn decl_scalar(kind: ResKind, c: u32) -> &'static str {
    if is_wide(kind, c) {
        "ulong"
    } else {
        tex_scalar(c)
    }
}

/// A 64-bit typed texture declared `ulong` ([`decl_scalar`]).
pub(super) fn is_wide(kind: ResKind, c: u32) -> bool {
    matches!(c, comp::U64 | comp::I64) && kind.is_texture()
}

const SWZ: [&str; 4] = ["x", "y", "z", "w"];

impl Gen<'_> {
    /// The slot a resource binds at in the slot models, and its range's room from there.
    fn slot_reg(&self, class: ResClass, r: &Resource) -> Result<(u32, u32)> {
        let map = match &self.opts.binding {
            super::Binding::SlotMap(m) => Some(m.as_slice()),
            _ => None,
        };
        slot_of(map, class, r.space, r.lower, r.size).ok_or_else(|| match map {
            None => Error::Unsupported(format!(
                "register space {} in the slot binding model",
                r.space
            )),
            Some(_) => Error::Unsupported(format!(
                "{class:?} register {} space {} x{} outside the root signature's ranges",
                r.lower, r.space, r.size
            )),
        })
    }

    /// The heap range a resource is read through (slot maps only).
    fn heap_range(&self, class: ResClass, r: &Resource) -> Option<(u32, u32, u32)> {
        match &self.opts.binding {
            super::Binding::SlotMap(m) => heap_of(m, class, r.space, r.lower, r.size),
            _ => None,
        }
    }

    fn resource(&self, class: ResClass, pos: usize) -> Result<&Resource> {
        self.sh
            .info
            .resources
            .list(class)
            .get(pos)
            .ok_or_else(|| Error::Malformed("resource".into()))
    }

    /// The (class, position) a handle value comes from (through annotateHandle).
    fn handle_source(&self, h: ValueId) -> Result<Option<(ResClass, usize)>> {
        let mut v = h;
        for _ in 0..8 {
            let val = self.value(v)?;
            let crate::ir::ValueKind::Inst(b, i) = val.kind else {
                return Ok(None);
            };
            let inst = self.inst_at(b, i)?;
            let crate::ir::Op::Call { callee, args } = &inst.op else {
                return unsupported("handle from a non-call (phi/select of handles)");
            };
            match self.dxop(*callee, args)? {
                Some(ops::CREATE_HANDLE) => {
                    let class = self
                        .const_int(
                            *args
                                .get(1)
                                .ok_or_else(|| Error::Malformed("createHandle".into()))?,
                        )
                        .and_then(|c| ResClass::from_u32(c as u32))
                        .ok_or_else(|| Error::Malformed("createHandle class".into()))?;
                    let id = self
                        .const_int(argv(args, 2)?)
                        .ok_or_else(|| Error::Unsupported("dynamic resource range id".into()))?;
                    let pos = self
                        .sh
                        .info
                        .resources
                        .list(class)
                        .iter()
                        .position(|r| i64::from(r.id) == id)
                        .ok_or_else(|| Error::Malformed(format!("no {class:?} range {id}")))?;
                    return Ok(Some((class, pos)));
                }
                Some(ops::CREATE_HANDLE_FROM_BINDING) => {
                    let (class, space, lower) = self.res_bind(argv(args, 1)?)?;
                    let pos = self
                        .sh
                        .info
                        .resources
                        .list(class)
                        .iter()
                        .position(|r| r.space == space && r.lower == lower)
                        .ok_or_else(|| {
                            Error::Malformed(format!(
                                "no {class:?} binding space {space} reg {lower}"
                            ))
                        })?;
                    return Ok(Some((class, pos)));
                }
                Some(ops::ANNOTATE_HANDLE) => v = argv(args, 1)?,
                Some(ops::CREATE_HANDLE_FROM_HEAP) => return Ok(None),
                _ => return unsupported("handle from an unknown operation"),
            }
        }
        unsupported("handle chain")
    }

    /// The `%dx.types.ResBind` constant: (lower, upper, space, class).
    fn res_bind(&self, v: ValueId) -> Result<(ResClass, u32, u32)> {
        let val = self.value(v)?;
        // `zeroinitializer` (Const::Null): register 0, space 0, class SRV: DXC folds the
        // all-zero ResBind of an SM 6.6 `t0` this way (createHandleFromBinding)
        if matches!(
            val.kind,
            crate::ir::ValueKind::Const(crate::ir::Const::Null)
        ) {
            return Ok((ResClass::Srv, 0, 0));
        }
        let crate::ir::ValueKind::Const(crate::ir::Const::Aggregate(e)) = &val.kind else {
            return unsupported("non-constant resource binding");
        };
        let get = |i: usize| e.get(i).and_then(|x| self.const_int(*x));
        let lower = get(0).ok_or_else(|| Error::Malformed("ResBind".into()))? as u32;
        let space = get(2).ok_or_else(|| Error::Malformed("ResBind".into()))? as u32;
        let class = get(3)
            .and_then(|c| ResClass::from_u32(c as u32))
            .ok_or_else(|| Error::Malformed("ResBind class".into()))?;
        Ok((class, space, lower))
    }

    /// Whether `v` is a `%dx.types.Handle` (an unknown type counts as one: the safe side).
    fn is_res_handle(&self, v: ValueId) -> bool {
        let Ok(t) = self.type_of(v) else {
            return true;
        };
        matches!(self.ty(t), Type::Struct { name: Some(n), .. } if n == "dx.types.Handle")
    }

    /// The def of a handle value (`may_reach_heap`).
    fn handle_def(&self, v: ValueId) -> HandleDef {
        let Ok(val) = self.value(v) else {
            return HandleDef::Unknown;
        };
        let crate::ir::ValueKind::Inst(b, i) = val.kind else {
            return HandleDef::Unknown;
        };
        let Ok(inst) = self.inst_at(b, i) else {
            return HandleDef::Unknown;
        };
        match &inst.op {
            crate::ir::Op::Call { callee, args } => match self.dxop(*callee, args) {
                Ok(Some(ops::CREATE_HANDLE | ops::CREATE_HANDLE_FROM_BINDING)) => HandleDef::Bound,
                Ok(Some(ops::CREATE_HANDLE_FROM_HEAP)) => HandleDef::Heap,
                Ok(Some(ops::ANNOTATE_HANDLE)) => match args.get(1) {
                    Some(&s) => HandleDef::Through(s),
                    None => HandleDef::Unknown,
                },
                _ => HandleDef::Unknown,
            },
            crate::ir::Op::Phi { incoming } => {
                HandleDef::Merge(incoming.iter().map(|x| x.0).collect())
            }
            crate::ir::Op::Select { t, f, .. } => HandleDef::Merge(vec![*t, *f]),
            _ => HandleDef::Unknown,
        }
    }

    fn mark(&mut self, h: ValueId, f: impl FnOnce(&mut Usage)) -> Result<()> {
        if let Some((c, p)) = self.handle_source(h)? {
            self.res.handle_res.insert(h, (c, p));
            f(self.res.usage.entry((class_key(c), p)).or_default());
        }
        Ok(())
    }

    /// Pre-pass over one dx.op call: resource usage.
    pub(super) fn scan_dxop(&mut self, inst: &Inst, op: u32, args: &[ValueId]) -> Result<()> {
        let _ = inst;
        self.scan_coverage(op, args)?;
        let h = || {
            args.get(1)
                .copied()
                .ok_or_else(|| Error::Malformed("handle argument".into()))
        };
        if op == ops::CREATE_HANDLE_FROM_HEAP {
            // SM 6.6 dynamic resources read the stage's heaps directly (slot maps)
            self.res.dynamic_heap = true;
        }
        // writes through heap views, classified per handle by the ops on it (before `mark`,
        // which refuses merged handles): every handle argument of an op not known read-only
        if !self.res.dynamic_writes && ops::may_write_through_handles(op) {
            for &a in args.iter().skip(1) {
                if self.is_res_handle(a) && may_reach_heap(a, |v| self.handle_def(v)) {
                    self.res.dynamic_writes = true;
                    break;
                }
            }
        }
        match op {
            ops::SAMPLE_CMP
            | ops::SAMPLE_CMP_LEVEL_ZERO
            | ops::SAMPLE_CMP_LEVEL
            | ops::SAMPLE_CMP_GRAD
            | ops::SAMPLE_CMP_BIAS
            | ops::TEXTURE_GATHER_CMP => self.mark(h()?, |u| {
                u.depth = true;
                u.read = true;
            })?,
            ops::SAMPLE
            | ops::SAMPLE_BIAS
            | ops::SAMPLE_LEVEL
            | ops::SAMPLE_GRAD
            | ops::TEXTURE_GATHER
            | ops::TEXTURE_GATHER_RAW
            | ops::TEXTURE_LOAD
            | ops::BUFFER_LOAD
            | ops::RAW_BUFFER_LOAD
            | ops::CALCULATE_LOD
            | ops::GET_DIMENSIONS => self.mark(h()?, |u| u.read = true)?,
            ops::TEXTURE_STORE | ops::BUFFER_STORE | ops::RAW_BUFFER_STORE => {
                self.mark(h()?, |u| u.write = true)?
            }
            ops::BUFFER_UPDATE_COUNTER => self.mark(h()?, |u| u.counter = true)?,
            ops::ATOMIC_BIN_OP | ops::ATOMIC_COMPARE_EXCHANGE => self.mark(h()?, |u| {
                u.atomic = true;
                u.read = true;
                u.write = true;
            })?,
            ops::C_BUFFER_LOAD_LEGACY | ops::C_BUFFER_LOAD => {
                let hv = h()?;
                // (a folded index reads the declared size: in range unchecked, past it 0)
                let dynamic = self.fold_int(argv(args, 2)?).is_none();
                self.mark(hv, |u| {
                    u.read = true;
                    u.dynamic_cb |= dynamic;
                })?
            }
            ops::CREATE_HANDLE | ops::CREATE_HANDLE_FROM_BINDING => {
                // every declared handle is bound, used or not
                if let Some(r) = inst.result
                    && let Some((c, p)) = self.handle_source(r)?
                {
                    self.res.usage.entry((class_key(c), p)).or_default();
                }
            }
            _ => {}
        }
        // the sampler operand of sampling ops
        if matches!(
            op,
            ops::SAMPLE
                | ops::SAMPLE_BIAS
                | ops::SAMPLE_LEVEL
                | ops::SAMPLE_GRAD
                | ops::SAMPLE_CMP
                | ops::SAMPLE_CMP_LEVEL_ZERO
                | ops::SAMPLE_CMP_LEVEL
                | ops::SAMPLE_CMP_GRAD
                | ops::SAMPLE_CMP_BIAS
                | ops::TEXTURE_GATHER
                | ops::TEXTURE_GATHER_CMP
                | ops::TEXTURE_GATHER_RAW
                | ops::CALCULATE_LOD
        ) && let Some(&s) = args.get(2)
        {
            self.mark(s, |u| u.read = true)?;
        }
        Ok(())
    }

    /// Declare every used resource (slot model).
    pub(super) fn declare_resources(&mut self) -> Result<()> {
        if let super::Binding::Root(_) = self.opts.binding {
            return self.declare_root();
        }
        let mut keys: Vec<(u8, usize)> = self.res.usage.keys().copied().collect();
        keys.sort();
        let mut uav_sizes = false;
        // buffer slots 0-15 the shader's raw UAVs (buffer(#)) and counters (buffer(8 + #))
        // take; SRVs bound as buffers get the free ones (SRVs sort first)
        let srv_buffers =
            self.opts.srv_buffers && matches!(self.kind, ShaderKind::Pixel | ShaderKind::Compute);
        let mut taken = 0u32;
        if srv_buffers {
            for &(ck, pos) in &keys {
                if ck != 1 {
                    continue;
                }
                let r = self.resource(ResClass::Uav, pos)?.clone();
                if !matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer)
                    || self.heap_range(ResClass::Uav, &r).is_some()
                {
                    continue;
                }
                let (reg, _) = self.slot_reg(ResClass::Uav, &r)?;
                if reg < MAX_UAVS {
                    taken |= 1 << reg;
                }
                let u = self.res.usage.get(&(ck, pos)).cloned().unwrap_or_default();
                if u.counter && reg < 8 {
                    taken |= 1u32
                        .checked_shl(UAV_COUNTER_SLOT_BASE.saturating_add(reg))
                        .unwrap_or(0);
                }
            }
        }
        // counter slots and raw UAV slots (buffers), checked for collisions after the loop
        let (mut counters, mut raw_slots) = (Vec::new(), Vec::new());
        // typed UAV texture slots taken (register mod 16, count), checked for overlaps
        let mut typed_slots: Vec<(u32, u32)> = Vec::new();
        // SRV textures held back for the texture record: (slot, MSL array length, MSL type,
        // name)
        let records = self.opts.texture_records
            && matches!(self.kind, ShaderKind::Vertex | ShaderKind::Pixel)
            && self.gsm.is_none()
            && self.tsm.is_none()
            && !matches!(self.opts.binding, super::Binding::Root(_));
        let mut rec_members: Vec<(u32, u32, String, String)> = Vec::new();
        for (ck, pos) in keys {
            let class = match ck {
                0 => ResClass::Srv,
                1 => ResClass::Uav,
                2 => ResClass::Cbv,
                _ => ResClass::Sampler,
            };
            let r = self.resource(class, pos)?.clone();
            let u = self.res.usage.get(&(ck, pos)).cloned().unwrap_or_default();
            // a pixel shader's rasterizer-ordered view joins raster order group 0
            // (`super::raster_order`, d3d12-raster.md): one group, as D3D12 orders every ROV
            // of a pixel together
            let mut ordered = class == ResClass::Uav
                && r.rov
                && self.kind == ShaderKind::Pixel
                && super::raster_order();
            if ordered && r.size != 1 {
                super::unordered_rov(ROV_ARRAY);
                ordered = false;
            }
            let group = if ordered {
                ", raster_order_group(0)"
            } else {
                ""
            };
            if let Some(h) = self.heap_range(class, &r) {
                if ordered {
                    super::unordered_rov(ROV_HEAP);
                }
                // heap-range UAVs: device memory through records, which the hull shader's
                // kernels and the domain shader's post-tessellation vertex function (Metal
                // vertex functions write device memory) reach too (Wicked's bindless DS)
                if class == ResClass::Uav
                    && self.kind != ShaderKind::Pixel
                    && !self.compute_like()
                    && !matches!(self.kind, ShaderKind::Hull | ShaderKind::Domain)
                {
                    return unsupported("UAVs outside pixel and compute shaders");
                }
                self.res.heap_res.insert((ck, pos), h);
                self.res.heap_uavs |= class == ResClass::Uav;
                continue;
            }
            let (reg, room) = self.slot_reg(class, &r)?;
            let count = if r.size == u32::MAX { 0 } else { r.size };
            let prefix = match class {
                ResClass::Srv => "t",
                ResClass::Uav => "u",
                ResClass::Cbv => "cb",
                ResClass::Sampler => "s",
            };
            // registers repeat across spaces (a slot map takes any space)
            let name = if r.space == 0 {
                format!("{prefix}{}", r.lower)
            } else {
                format!("{prefix}{}_s{}", r.lower, r.space)
            };
            // the MSL array length (set by the array branches)
            let mut slots = 1;
            let mut buffer = false;
            let (slot, decl) = match (class, r.kind) {
                (ResClass::Cbv, _) => {
                    if r.size != 1 {
                        return unsupported("constant buffer arrays");
                    }
                    if reg >= MAX_CBUFFERS {
                        return unsupported("constant buffer register >= 14");
                    }
                    let slot = CBUFFER_SLOT_BASE.saturating_add(reg);
                    let bytes = if u.dynamic_cb {
                        65536
                    } else {
                        cb_declared_rows(r.cb_size).saturating_mul(16)
                    };
                    self.res.cb_bindings.push(super::CbBinding {
                        register: reg,
                        space: 0,
                        slot,
                        bytes,
                    });
                    // MslOpt::CB: a sized struct the compiler may preload (the executor binds
                    // `bytes`, padded)
                    if self.opts.msl.has(MslOpt::CB) && !u.dynamic_cb {
                        let _ = writeln!(
                            self.res.cb_structs,
                            "struct VmmCb_{name} {{\n    uint4 v[{}];\n}};\n",
                            bytes / 16
                        );
                        self.res.cb_refs.insert((ck, pos));
                        (
                            slot,
                            format!("constant VmmCb_{name} &{name} [[buffer({slot})]]"),
                        )
                    } else {
                        (slot, format!("constant uint4 *{name} [[buffer({slot})]]"))
                    }
                }
                (ResClass::Sampler, _) => {
                    let n = self.array_len(reg, room, r.size, MAX_SAMPLERS)?;
                    slots = n;
                    let ty = if n > 1 {
                        format!("array<sampler, {n}>")
                    } else {
                        "sampler".into()
                    };
                    (reg, format!("{ty} {name} [[sampler({reg})]]"))
                }
                (ResClass::Srv, ResKind::RawBuffer | ResKind::StructuredBuffer)
                    if srv_buffers && r.size == 1 && taken != 0xFFFF =>
                {
                    let n = self.array_len(reg, room, r.size, MAX_TEXTURES)?;
                    debug_assert_eq!(n, 1);
                    let slot = (!taken).trailing_zeros();
                    taken |= 1 << slot;
                    uav_sizes = true;
                    buffer = true;
                    self.res.srv_buffer_slots.insert((ck, pos), slot);
                    (
                        slot,
                        format!("device const uint *{name} [[buffer({slot})]]"),
                    )
                }
                (ResClass::Srv, ResKind::RawBuffer | ResKind::StructuredBuffer) => {
                    let n = self.array_len(reg, room, r.size, MAX_TEXTURES)?;
                    slots = n;
                    let ty = arr("texture_buffer<uint>", n);
                    if records {
                        rec_members.push((reg, n, ty, name.clone()));
                        (reg, String::new())
                    } else {
                        (reg, format!("{ty} {name} [[texture({reg})]]"))
                    }
                }
                (ResClass::Srv, k) => {
                    let n = self.array_len(reg, room, r.size, MAX_TEXTURES)?;
                    slots = n;
                    let t = texture_type(k, decl_scalar(k, r.comp), u.depth, "")?;
                    if records {
                        rec_members.push((reg, n, arr(&t, n), name.clone()));
                        (reg, String::new())
                    } else {
                        (reg, format!("{} {name} [[texture({reg})]]", arr(&t, n)))
                    }
                }
                (ResClass::Uav, ResKind::RawBuffer | ResKind::StructuredBuffer) => {
                    if self.kind != ShaderKind::Pixel && !self.compute_like() {
                        return unsupported("UAVs outside pixel and compute shaders");
                    }
                    if r.size != 1 {
                        return unsupported("raw/structured UAV arrays");
                    }
                    if reg >= MAX_UAVS {
                        return unsupported("UAV register >= 16 in the slot model");
                    }
                    uav_sizes = true;
                    let slot = UAV_BUFFER_SLOT_BASE.saturating_add(reg);
                    // counters sit at buffer(8 + #), below the constant buffers (16): u0-u7
                    // only (a raw UAV at that slot makes the library fail to compile)
                    if u.counter && reg >= 8 {
                        return unsupported("UAV counter on a register >= 8 in the slot model");
                    }
                    raw_slots.push((reg, slot));
                    if u.counter {
                        counters.push((reg, UAV_COUNTER_SLOT_BASE.saturating_add(reg)));
                        self.params.push(format!(
                            "device atomic_uint *{name}_ctr [[buffer({})]]",
                            UAV_COUNTER_SLOT_BASE.saturating_add(reg)
                        ));
                    }
                    let coherent = if coherent_uav(&r) {
                        COHERENT_BUFFER
                    } else {
                        ""
                    };
                    (
                        slot,
                        format!("{coherent}device uint *{name} [[buffer({slot}){group}]]"),
                    )
                }
                (ResClass::Uav, k) => {
                    if self.kind != ShaderKind::Pixel && !self.compute_like() {
                        return unsupported("UAVs outside pixel and compute shaders");
                    }
                    // a slot map may number typed UAVs apart from raw ones, at UAV slots
                    // 16-31 (vmmate-d3d12 `stage_binds`, protocol 1.14): slot 16 + k binds
                    // at register u`k`'s texture slot
                    let apart = matches!(self.opts.binding, super::Binding::SlotMap(_))
                        && (MAX_UAVS..2 * MAX_UAVS).contains(&reg);
                    if reg >= MAX_UAVS && !apart {
                        return unsupported("UAV register >= 16 in the slot model");
                    }
                    let treg = reg % MAX_UAVS;
                    // an array takes consecutive UAV slots (texture(112 + # + i))
                    let n = self.array_len(treg, room, r.size, MAX_UAVS)?;
                    slots = n;
                    if let Some(&(a, an)) = typed_slots
                        .iter()
                        .find(|&&(a, an)| treg < a.saturating_add(an) && a < treg.saturating_add(n))
                    {
                        return unsupported(format!(
                            "typed UAVs u{reg} x{n} and texture slots {a}..{} overlap in the slot model",
                            a.saturating_add(an)
                        ));
                    }
                    typed_slots.push((treg, n));
                    let access = if u.atomic || (u.read && u.write) {
                        "access::read_write"
                    } else if u.write {
                        "access::write"
                    } else {
                        "access::read"
                    };
                    let access = if coherent_uav(&r) {
                        format!("{access}, {COHERENT_TEXTURE}")
                    } else {
                        access.to_string()
                    };
                    let t = texture_type(k, decl_scalar(k, r.comp), false, &access)?;
                    let slot = UAV_TEXTURE_SLOT_BASE.saturating_add(treg);
                    (
                        slot,
                        format!("{} {name} [[texture({slot}){group}]]", arr(&t, n)),
                    )
                }
            };
            if !decl.is_empty() {
                self.params.push(decl);
            }
            self.res.names.insert((ck, pos), name);
            self.res.bindings.push(ResourceBinding {
                class,
                kind: r.kind,
                register: reg,
                space: 0,
                count,
                slots,
                slot,
                depth: u.depth,
                read: u.read,
                write: u.write,
                atomic: u.atomic,
                stride: r.stride,
                buffer,
                counter: u.counter && class == ResClass::Uav,
            });
        }
        // A counter of u# sits at buffer(8 + #), the slot of raw UAV u(8 + #): a shader with
        // both cannot be placed in the slot model (Metal would refuse the duplicate index).
        for &(c, cs) in &counters {
            if let Some(&(r, _)) = raw_slots.iter().find(|&&(_, s)| s == cs) {
                return unsupported(format!(
                    "UAV counter of u{c} and raw UAV u{r} share buffer({cs}) in the slot model"
                ));
            }
        }
        if uav_sizes {
            self.res.uav_sizes = true;
            self.params.push(format!(
                "constant uint *vmm_uav_sizes [[buffer({UAV_SIZES_SLOT})]]"
            ));
        }
        if !rec_members.is_empty() {
            rec_members.sort_by_key(|m| m.0);
            // ranges a slot map placed on overlapping slots (t0[4] and t2 of another space):
            // the members' order would not be the executor's register-sorted id order
            let overlap = rec_members.windows(2).any(|w| match w {
                [a, b] => u64::from(a.0).saturating_add(u64::from(a.1.max(1))) > u64::from(b.0),
                _ => false,
            });
            // buffer(TEXTURE_RECORD_SLOT) is cb13's and the heap arguments' slot too
            let taken = overlap
                || self
                    .res
                    .cb_bindings
                    .iter()
                    .any(|c| c.slot == TEXTURE_RECORD_SLOT)
                || !self.res.heap_res.is_empty()
                || (self.res.dynamic_heap
                    && matches!(self.opts.binding, super::Binding::SlotMap(_)));
            if taken {
                for (reg, _, ty, name) in &rec_members {
                    self.params.push(format!("{ty} {name} [[texture({reg})]]"));
                }
            } else {
                let mut st = String::from("struct VmmTexRec {\n");
                for (_, _, ty, name) in &rec_members {
                    st.push_str(&format!("    {ty} {name};\n"));
                    self.io
                        .prologue
                        .push(format!("constant {ty} &{name} = vmm_tr.{name};"));
                }
                st.push_str("};\n\n");
                self.root_types.push_str(&st);
                self.params.push(format!(
                    "constant VmmTexRec &vmm_tr [[buffer({TEXTURE_RECORD_SLOT})]]"
                ));
                self.res.texture_records = true;
            }
        }
        // SM 6.6 dynamic resources: writes classified per handle in every stage (a writing
        // vertex, hull or domain shader keeps its pre-pass in order; a read-only bindless one
        // is hoisted and declares its heaps read-only; design 12.28)
        if self.res.dynamic_heap && matches!(self.opts.binding, super::Binding::SlotMap(_)) {
            self.res.heap_uavs |= self.res.dynamic_writes;
        }
        if !self.res.heap_res.is_empty()
            || (self.res.dynamic_heap && matches!(self.opts.binding, super::Binding::SlotMap(_)))
        {
            if self
                .res
                .cb_bindings
                .iter()
                .any(|c| c.slot == HEAP_ARGS_SLOT)
            {
                return unsupported(
                    "14 constant buffers and heap ranges in one stage (buffer 29 is both)",
                );
            }
            self.declare_heap_records();
            self.root_types.push_str(&format!(
                "struct VmmHeapArgs {{\n    device const uchar *res;\n    device const uchar *smp;\n    uint res_count;\n    uint smp_count;\n    uint base[{HEAP_TABLES}];\n}};\n\n"
            ));
            self.params.push(format!(
                "constant VmmHeapArgs &vmm_ha [[buffer({HEAP_ARGS_SLOT})]]"
            ));
            self.res.heap_args = true;
        }
        Ok(())
    }

    /// Elements of a resource array at slot `reg` (`size` registers, u32::MAX unbounded), within
    /// its range's `room` and the class's slot `limit`.
    fn array_len(&self, reg: u32, room: u32, size: u32, limit: u32) -> Result<u32> {
        if reg >= limit {
            return unsupported(format!("register {reg} past the slot limit {limit}"));
        }
        let room = limit.saturating_sub(reg).min(room);
        Ok(if size == u32::MAX {
            room
        } else {
            size.min(room)
        }
        .max(1))
    }

    /// Emit a handle-creating op: record the handle (no code unless the index is dynamic).
    pub(super) fn create_handle(&mut self, r: ValueId, op: u32, args: &[ValueId]) -> Result<()> {
        if let super::Binding::Root(_) = self.opts.binding {
            return self.create_handle_root(r, op, args);
        }
        if op == ops::ANNOTATE_HANDLE
            && let Some((idx, sampler)) = self.heap_pending.get(&argv(args, 1)?).cloned()
        {
            let h = self.heap_from_props(r, &idx, sampler, argv(args, 2)?)?;
            self.handles.insert(r, h);
            return Ok(());
        }
        if op == ops::ANNOTATE_HANDLE {
            let src =
                self.handles.get(&argv(args, 1)?).cloned().ok_or_else(|| {
                    Error::Unsupported("annotateHandle of an unknown handle".into())
                })?;
            self.handles.insert(r, src);
            return Ok(());
        }
        if op == ops::CREATE_HANDLE_FROM_HEAP {
            // SM 6.6 dynamic resources with a slot map: absolute indices into the stage's
            // heaps (`VmmHeapArgs`), clamped to the null record
            if !matches!(self.opts.binding, super::Binding::SlotMap(_)) {
                return unsupported(
                    "ResourceDescriptorHeap (SM 6.6 dynamic resources) without a slot map",
                );
            }
            let e = self.val(argv(args, 1)?)?;
            let sampler = self
                .const_int(argv(args, 2)?)
                .ok_or_else(|| Error::Malformed("createHandleFromHeap heap kind".into()))?
                != 0;
            let cnt = if sampler {
                "vmm_ha.smp_count"
            } else {
                "vmm_ha.res_count"
            };
            let v = format!("vmm_h{r}");
            self.locals.push(format!("uint {v};"));
            self.line(&format!(
                "{v} = uint({e}); {v} = {v} < {cnt} ? {v} : {cnt};"
            ));
            self.heap_pending.insert(r, (v, sampler));
            return Ok(());
        }
        let (class, pos) = self
            .handle_source(r)?
            .ok_or_else(|| Error::Malformed("handle source".into()))?;
        let res = self.resource(class, pos)?.clone();
        let index = match op {
            ops::CREATE_HANDLE => argv(args, 3)?,
            _ => argv(args, 2)?,
        };
        if let Some(&(table, off, room)) = self.res.heap_res.get(&(class_key(class), pos)) {
            let depth = self
                .res
                .usage
                .get(&(class_key(class), pos))
                .is_some_and(|u| u.depth);
            let h = self.slot_heap_handle(r, &res, index, table, off, room, depth)?;
            self.handles.insert(r, h);
            return Ok(());
        }
        let (reg, room) = self.slot_reg(class, &res)?;
        let name = self
            .res
            .names
            .get(&(class_key(class), pos))
            .cloned()
            .ok_or_else(|| Error::Malformed("undeclared resource".into()))?;
        let u = self
            .res
            .usage
            .get(&(class_key(class), pos))
            .cloned()
            .unwrap_or_default();
        let expr = if res.size == 1 && self.res.cb_refs.contains(&(class_key(class), pos)) {
            format!("{name}.v")
        } else if res.size == 1 {
            name.clone()
        } else {
            let limit = match class {
                ResClass::Sampler => MAX_SAMPLERS,
                ResClass::Uav => MAX_UAVS,
                _ => MAX_TEXTURES,
            };
            // typed UAV arrays numbered apart (slots 16-31) as declared
            let reg = if class == ResClass::Uav {
                reg % MAX_UAVS
            } else {
                reg
            };
            let n = self.array_len(reg, room, res.size, limit)?;
            match self.const_int(index) {
                Some(c) => {
                    let k = c.saturating_sub(i64::from(res.lower));
                    if k < 0 || k >= i64::from(n) {
                        return malformed("constant resource index out of range");
                    }
                    format!("{name}[{k}]")
                }
                None => {
                    let e = self.val(index)?;
                    let v = format!("vmm_h{r}");
                    self.locals.push(format!("uint {v};"));
                    self.line(&format!(
                        "{v} = min(uint({e}) - {}u, {}u);",
                        res.lower,
                        n.saturating_sub(1)
                    ));
                    format!("{name}[{v}]")
                }
            }
        };
        let size = match (class, res.kind) {
            (ResClass::Uav, ResKind::RawBuffer | ResKind::StructuredBuffer) => {
                Some(format!("vmm_uav_sizes[{reg}]"))
            }
            (ResClass::Srv, ResKind::RawBuffer | ResKind::StructuredBuffer) => self
                .res
                .srv_buffer_slots
                .get(&(class_key(class), pos))
                .map(|s| format!("vmm_uav_sizes[{s}]")),
            _ => None,
        };
        let cb_rows = if class == ResClass::Cbv {
            if u.dynamic_cb {
                4096
            } else {
                cb_declared_rows(res.cb_size)
            }
        } else {
            0
        };
        self.handles.insert(
            r,
            Handle {
                class,
                kind: res.kind,
                comp: res.comp,
                stride: res.stride,
                expr,
                size,
                depth: u.depth,
                cb_rows,
                root_constants: None,
                heap: None,
            },
        );
        Ok(())
    }

    fn create_handle_root(&mut self, r: ValueId, op: u32, args: &[ValueId]) -> Result<()> {
        match op {
            ops::CREATE_HANDLE_FROM_HEAP => {
                let e = self.val(argv(args, 1)?)?;
                let sampler = self
                    .const_int(argv(args, 2)?)
                    .ok_or_else(|| Error::Malformed("createHandleFromHeap heap kind".into()))?
                    != 0;
                let cnt = if sampler {
                    "vmm_heaps.smp_count"
                } else {
                    "vmm_heaps.res_count"
                };
                let v = format!("vmm_h{r}");
                self.locals.push(format!("uint {v};"));
                self.line(&format!("{v} = uint({e}); {v} = {v} < {cnt} ? {v} : 0u;"));
                self.heap_pending.insert(r, (v, sampler));
                Ok(())
            }
            ops::ANNOTATE_HANDLE => {
                if let Some((idx, sampler)) = self.heap_pending.get(&argv(args, 1)?).cloned() {
                    let h = self.heap_from_props(r, &idx, sampler, argv(args, 2)?)?;
                    self.handles.insert(r, h);
                } else {
                    let src = self.handle(argv(args, 1)?)?;
                    self.handles.insert(r, src);
                }
                Ok(())
            }
            _ => {
                let (class, pos) = self
                    .handle_source(r)?
                    .ok_or_else(|| Error::Malformed("handle source".into()))?;
                let res = self.resource(class, pos)?.clone();
                let depth = self
                    .res
                    .usage
                    .get(&(class_key(class), pos))
                    .is_some_and(|u| u.depth);
                let index = if op == ops::CREATE_HANDLE {
                    argv(args, 3)?
                } else {
                    argv(args, 2)?
                };
                let h = self.root_handle(r, &res, index, depth)?;
                self.handles.insert(r, h);
                Ok(())
            }
        }
    }

    pub(super) fn handle(&self, v: ValueId) -> Result<Handle> {
        self.handles
            .get(&v)
            .cloned()
            .ok_or_else(|| Error::Malformed(format!("value {v} is not a handle")))
    }

    // ---- constant buffers ----

    pub(super) fn cbuffer_load_legacy(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.class != ResClass::Cbv {
            return malformed("cbufferLoadLegacy on a non-CBV");
        }
        // MslOpt::SPECLOAD: dynamic rows are read clamped into the buffer and D3D's zero is
        // selected, so no branch wraps the read
        let spec = self.spec_reads(&h);
        let row = if let Some(num) = h.root_constants {
            let rv = match self.const_int(argv(args, 2)?) {
                Some(c) => format!("{}u", c as u32),
                None => format!("uint({})", self.val(argv(args, 2)?)?),
            };
            let p = &h.expr;
            let comps: Vec<String> = (0..4)
                .map(|k| {
                    let (i, last) = (format!("{rv} * 4u + {k}u"), num.saturating_sub(1));
                    if spec {
                        format!("select(0u, {p}[min({i}, {last}u)], {i} < {num}u)")
                    } else {
                        format!("({i} < {num}u ? {p}[min({i}, {last}u)] : 0u)")
                    }
                })
                .collect();
            format!("uint4({})", comps.join(", "))
        } else if let Some(size) = &h.size {
            let rv = match self.const_int(argv(args, 2)?) {
                Some(c) => format!("{}u", c as u32),
                None => format!("uint({})", self.val(argv(args, 2)?)?),
            };
            let rows = format!("min({size} / 16u, 4096u)");
            if spec {
                format!(
                    "select(uint4(0), {}[min({rv}, max({rows}, 1u) - 1u)], {rv} < {rows})",
                    h.expr
                )
            } else {
                format!("({rv} < {rows} ? {}[{rv}] : uint4(0))", h.expr)
            }
        } else {
            // constant rows (folded: DXC leaves `(128 + 0) >> 4` chains) within the bound
            // size are read unchecked; past it D3D reads 0
            match self.fold_int(argv(args, 2)?) {
                Some(c) if c >= 0 && c < i64::from(h.cb_rows) => format!("{}[{c}]", h.expr),
                Some(_) => "uint4(0)".to_string(),
                None => {
                    let e = self.val(argv(args, 2)?)?;
                    let (n, cb) = (h.cb_rows, &h.expr);
                    if spec && n > 0 {
                        format!(
                            "select(uint4(0), {cb}[min(uint({e}), {}u)], uint({e}) < {n}u)",
                            n.saturating_sub(1)
                        )
                    } else {
                        format!("(uint({e}) < {n}u ? {cb}[uint({e})] : uint4(0))")
                    }
                }
            }
        };
        let r = r.ok_or_else(|| Error::Malformed("cbufferLoadLegacy result".into()))?;
        let name = self.def(r, ty)?;
        let tmp = format!("vmm_cb{r}");
        self.line(&format!("uint4 {tmp} = {row};"));
        let Type::Struct { elems, .. } = self.ty(ty).clone() else {
            return malformed("CBufRet type");
        };
        let et = elems
            .first()
            .copied()
            .ok_or_else(|| Error::Malformed("CBufRet".into()))?;
        let mut parts = Vec::new();
        match (self.ty(et).clone(), elems.len()) {
            (Type::Float, 4) => {
                for c in SWZ {
                    parts.push(format!("as_type<float>({tmp}.{c})"));
                }
            }
            (Type::Int(32), 4) => {
                for c in SWZ {
                    parts.push(format!("{tmp}.{c}"));
                }
            }
            (Type::Half, 8) => {
                for k in 0..8 {
                    parts.push(format!(
                        "as_type<half2>({tmp}.{})[{}]",
                        super::io::swz((k / 2) as u32)?,
                        k % 2
                    ));
                }
            }
            (Type::Int(16), 8) => {
                for k in 0..8 {
                    parts.push(format!(
                        "as_type<ushort2>({tmp}.{})[{}]",
                        super::io::swz((k / 2) as u32)?,
                        k % 2
                    ));
                }
            }
            (Type::Int(64), 2) => {
                parts.push(format!("as_type<ulong>({tmp}.xy)"));
                parts.push(format!("as_type<ulong>({tmp}.zw)"));
            }
            (Type::Double, _) => return unsupported("double constant buffer loads"),
            _ => return unsupported("CBufRet layout"),
        }
        let st = self.msl_ty(ty)?;
        self.line(&format!("{name} = {st}{{{}}};", parts.join(", ")));
        Ok(())
    }

    /// `cbufferLoad(handle, byteOffset, alignment)` (a scalar).
    pub(super) fn cbuffer_load(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.root_constants.is_some() || h.size.is_some() {
            return unsupported("cbufferLoad (byte-addressed) in the root binding model");
        }
        if self.int_width(ty) == 64 || matches!(self.ty(ty), Type::Double) {
            return unsupported("64-bit cbufferLoad");
        }
        let t = self.msl_ty(ty)?;
        let (word, off) = match self.fold_int(argv(args, 2)?) {
            // a constant offset: one constant row and component, or 0 past the bound size
            Some(c) if c >= 0 && c / 16 < i64::from(h.cb_rows) => (
                format!("{}[{}u][{}u]", h.expr, c / 16, (c / 4) & 3),
                format!("{}u", c as u32),
            ),
            Some(c) => ("0u".to_string(), format!("{}u", c as u32)),
            None => {
                let off = self.val(argv(args, 2)?)?;
                let (n, cb) = (h.cb_rows, &h.expr);
                let row = format!("uint({off}) / 16u");
                let word = if self.spec_reads(&h) && n > 0 {
                    format!(
                        "select(0u, {cb}[min({row}, {}u)][(uint({off}) / 4u) & 3u], {row} < {n}u)",
                        n.saturating_sub(1)
                    )
                } else {
                    format!("({row} < {n}u ? {cb}[{row}][(uint({off}) / 4u) & 3u] : 0u)")
                };
                (word, off)
            }
        };
        let e = match t.as_str() {
            "float" => format!("as_type<float>({word})"),
            "half" => format!("as_type<half2>({word})[(uint({off}) >> 1) & 1u]"),
            "ushort" => format!("as_type<ushort2>({word})[(uint({off}) >> 1) & 1u]"),
            _ => word,
        };
        self.assign(r, ty, &e)
    }

    // ---- textures ----

    /// Coordinate and array-slice expressions for sampling (float coordinates).
    fn sample_coords(&mut self, h: &Handle, c: &[ValueId]) -> Result<(String, Option<String>)> {
        let mut v = Vec::new();
        for &x in c {
            v.push(if self.is_undef(x) {
                "0.0f".to_string()
            } else {
                self.val(x)?
            });
        }
        let v: [String; 4] = fixed(v);
        let t = &h.expr;
        let slice =
            |s: &str| format!("uint(clamp(rint({s}), 0.0f, float({t}.get_array_size()) - 1.0f))");
        Ok(match h.kind {
            ResKind::Texture1D => (format!("float2({}, 0.5f)", v[0]), None),
            ResKind::Texture1DArray => (format!("float2({}, 0.5f)", v[0]), Some(slice(&v[1]))),
            ResKind::Texture2D => (format!("float2({}, {})", v[0], v[1]), None),
            ResKind::Texture2DArray => (format!("float2({}, {})", v[0], v[1]), Some(slice(&v[2]))),
            ResKind::Texture3D | ResKind::TextureCube => {
                (format!("float3({}, {}, {})", v[0], v[1], v[2]), None)
            }
            ResKind::TextureCubeArray => (
                format!("float3({}, {}, {})", v[0], v[1], v[2]),
                Some(slice(&v[3])),
            ),
            k => return unsupported(format!("sampling a {k:?}")),
        })
    }

    /// Constant texel offsets, or None when all are zero.
    fn offsets(&self, h: &Handle, o: &[ValueId]) -> Result<Option<String>> {
        let n = match h.kind {
            ResKind::Texture1D | ResKind::Texture1DArray => 1,
            ResKind::Texture2D
            | ResKind::Texture2DArray
            | ResKind::Texture2DMS
            | ResKind::Texture2DMSArray => 2,
            ResKind::Texture3D => 3,
            _ => 0,
        };
        let mut vals = Vec::new();
        for &x in o.iter().take(n) {
            if self.is_undef(x) {
                vals.push(0);
            } else {
                match self.const_int(x) {
                    Some(c) => vals.push(c),
                    None => return unsupported("non-constant texel offsets"),
                }
            }
        }
        if vals.iter().all(|&x| x == 0) {
            return Ok(None);
        }
        let vals: [i64; 3] = fixed(vals);
        let clampv = |x: i64| x.clamp(-8, 7);
        Ok(Some(match h.kind {
            ResKind::Texture1D | ResKind::Texture1DArray => format!("int2({}, 0)", clampv(vals[0])),
            ResKind::Texture3D => format!(
                "int3({}, {}, {})",
                clampv(vals[0]),
                clampv(vals[1]),
                clampv(vals[2])
            ),
            _ => format!("int2({}, {})", clampv(vals[0]), clampv(vals[1])),
        }))
    }

    fn grad(&mut self, h: &Handle, dx: &[ValueId], dy: &[ValueId]) -> Result<String> {
        let mut f = |v: &[ValueId], n: usize| -> Result<String> {
            let mut p = Vec::new();
            for &x in v.iter().take(n) {
                p.push(if self.is_undef(x) {
                    "0.0f".into()
                } else {
                    self.val(x)?
                });
            }
            Ok(p.join(", "))
        };
        Ok(match h.kind {
            ResKind::Texture1D | ResKind::Texture1DArray => {
                format!(
                    "gradient2d(float2({}, 0.0f), float2({}, 0.0f))",
                    f(dx, 1)?,
                    f(dy, 1)?
                )
            }
            ResKind::Texture2D | ResKind::Texture2DArray => {
                format!("gradient2d(float2({}), float2({}))", f(dx, 2)?, f(dy, 2)?)
            }
            ResKind::Texture3D => {
                format!("gradient3d(float3({}), float3({}))", f(dx, 3)?, f(dy, 3)?)
            }
            ResKind::TextureCube | ResKind::TextureCubeArray => {
                format!("gradientcube(float3({}), float3({}))", f(dx, 3)?, f(dy, 3)?)
            }
            _ => return unsupported("gradient sampling of this kind"),
        })
    }

    /// Build a ResRet struct value from a 4-vector expression.
    fn resret(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        v4: &str,
        scalar_src: &str,
    ) -> Result<()> {
        let Some(r) = r else {
            self.line(&format!("(void)({v4});"));
            return Ok(());
        };
        let name = self.def(r, ty)?;
        let Type::Struct { elems, .. } = self.ty(ty).clone() else {
            return malformed("ResRet type");
        };
        let tmp = format!("vmm_r{r}");
        self.line(&format!("{scalar_src}4 {tmp} = {v4};"));
        let mut parts = Vec::new();
        for (i, &et) in elems.iter().enumerate().take(4) {
            let t = self.msl_ty(et)?;
            parts.push(format!("{t}({tmp}.{})", super::io::swz(i as u32)?));
        }
        // status (CheckAccessFullyMapped): always mapped
        for _ in 4..elems.len() {
            parts.push("0xFFFFFFFFu".into());
        }
        let st = self.msl_ty(ty)?;
        self.line(&format!("{name} = {st}{{{}}};", parts.join(", ")));
        Ok(())
    }

    pub(super) fn sample(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        op: u32,
        args: &[ValueId],
    ) -> Result<()> {
        let mut h = self.handle(argv(args, 1)?)?;
        if matches!(
            op,
            ops::SAMPLE_CMP
                | ops::SAMPLE_CMP_LEVEL_ZERO
                | ops::SAMPLE_CMP_LEVEL
                | ops::SAMPLE_CMP_BIAS
                | ops::SAMPLE_CMP_GRAD
        ) {
            h = self.for_compare(h)?;
        }
        let s = self.handle(argv(args, 2)?)?;
        if h.class != ResClass::Srv || !h.kind.is_texture() {
            return malformed("sampling a non-texture");
        }
        let (coord, slice) = self.sample_coords(&h, argslice(args, 3, 7)?)?;
        let off = self.offsets(&h, argslice(args, 7, 10)?)?;
        let cube = matches!(h.kind, ResKind::TextureCube | ResKind::TextureCubeArray);
        let mut a = vec![s.expr.clone(), coord];
        if let Some(sl) = slice {
            a.push(sl);
        }
        let opt_clamp = |g: &mut Self, v: ValueId| -> Result<Option<String>> {
            if g.is_undef(v) {
                return Ok(None);
            }
            if let Ok(crate::ir::Value {
                kind: crate::ir::ValueKind::Const(crate::ir::Const::Float(b)),
                ..
            }) = g.value(v)
                && f32::from_bits(*b as u32) == 0.0
            {
                return Ok(None);
            }
            Ok(Some(format!("min_lod_clamp({})", g.val(v)?)))
        };
        let scalar = tex_scalar(h.comp);
        // compute shaders (SM 6.6): implicit LOD from the quad's gradients (cov.rs)
        let cs = self.cs_derivatives();
        let coords = argslice(args, 3, 7)?;
        let call = match op {
            ops::SAMPLE => {
                if cs {
                    a.push(self.cs_gradient(h.kind, coords, None)?);
                }
                if let Some(c) = opt_clamp(self, argv(args, 10)?)? {
                    a.push(c);
                }
                "sample"
            }
            ops::SAMPLE_BIAS if cs => {
                a.push(self.cs_gradient(h.kind, coords, Some(argv(args, 10)?))?);
                if let Some(c) = opt_clamp(self, argv(args, 11)?)? {
                    a.push(c);
                }
                "sample"
            }
            ops::SAMPLE_BIAS => {
                a.push(format!("bias({})", self.val(argv(args, 10)?)?));
                "sample"
            }
            ops::SAMPLE_LEVEL => {
                a.push(format!("level({})", self.val(argv(args, 10)?)?));
                "sample"
            }
            ops::SAMPLE_GRAD => {
                a.push(self.grad(&h, argslice(args, 10, 13)?, argslice(args, 13, 16)?)?);
                "sample"
            }
            ops::SAMPLE_CMP
            | ops::SAMPLE_CMP_LEVEL_ZERO
            | ops::SAMPLE_CMP_LEVEL
            | ops::SAMPLE_CMP_BIAS
            | ops::SAMPLE_CMP_GRAD => {
                let _ = &h;
                let cmpv = self.val(argv(args, 10)?)?;
                a.push(cmpv);
                match op {
                    ops::SAMPLE_CMP_LEVEL_ZERO => a.push("level(0)".into()),
                    ops::SAMPLE_CMP_LEVEL => {
                        a.push(format!("level({})", self.val(argv(args, 11)?)?))
                    }
                    ops::SAMPLE_CMP_BIAS if cs => {
                        a.push(self.cs_gradient(h.kind, coords, Some(argv(args, 11)?))?);
                        if let Some(c) = opt_clamp(self, argv(args, 12)?)? {
                            a.push(c);
                        }
                    }
                    ops::SAMPLE_CMP_BIAS => a.push(format!("bias({})", self.val(argv(args, 11)?)?)),
                    ops::SAMPLE_CMP_GRAD => {
                        a.push(self.grad(&h, argslice(args, 11, 14)?, argslice(args, 14, 17)?)?)
                    }
                    _ => {
                        if cs {
                            a.push(self.cs_gradient(h.kind, coords, None)?);
                        }
                        if let Some(c) = opt_clamp(self, argv(args, 11)?)? {
                            a.push(c);
                        }
                    }
                }
                "sample_compare"
            }
            _ => return malformed("sample op"),
        };
        if let Some(o) = off {
            if cube {
                return malformed("offsets on cube sampling");
            }
            a.push(o);
        }
        let e = format!("{}.{call}({})", h.expr, a.join(", "));
        let v4 = if call == "sample_compare" || h.depth {
            format!("float4({e}, 0.0f, 0.0f, 0.0f)")
        } else {
            e
        };
        self.resret(
            r,
            ty,
            &v4,
            if call == "sample_compare" || h.depth {
                "float"
            } else {
                scalar
            },
        )
    }

    pub(super) fn gather(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        op: u32,
        args: &[ValueId],
    ) -> Result<()> {
        let mut h = self.handle(argv(args, 1)?)?;
        if op == ops::TEXTURE_GATHER_CMP {
            h = self.for_compare(h)?;
        }
        let s = self.handle(argv(args, 2)?)?;
        let (coord, slice) = self.sample_coords(&h, argslice(args, 3, 7)?)?;
        let off = self.offsets(&h, &[argv(args, 7)?, argv(args, 8)?, argv(args, 8)?])?;
        let channel = if op == ops::TEXTURE_GATHER_RAW {
            self.gather_raw_ok(h.comp, h.depth, ty)?;
            0
        } else {
            self.const_int(argv(args, 9)?).unwrap_or(0)
        };
        let mut a = vec![s.expr.clone(), coord];
        if let Some(sl) = slice {
            a.push(sl);
        }
        let scalar = tex_scalar(h.comp);
        let e = if op == ops::TEXTURE_GATHER_CMP {
            a.push(self.val(argv(args, 10)?)?);
            if let Some(o) = off {
                a.push(o);
            }
            format!("{}.gather_compare({})", h.expr, a.join(", "))
        } else {
            if h.depth {
                if let Some(o) = off {
                    a.push(o);
                }
                format!("{}.gather({})", h.expr, a.join(", "))
            } else {
                let cube = matches!(h.kind, ResKind::TextureCube | ResKind::TextureCubeArray);
                if !cube {
                    a.push(off.unwrap_or_else(|| "int2(0)".into()));
                }
                a.push(format!(
                    "component::{}",
                    super::io::swz((channel as u32).min(3))?
                ));
                format!("{}.gather({})", h.expr, a.join(", "))
            }
        };
        self.resret(r, ty, &e, if h.depth { "float" } else { scalar })
    }

    /// Integer texel coordinates and array slice for loads / stores.
    pub(super) fn int_coords(
        &mut self,
        h: &Handle,
        c: &[ValueId],
    ) -> Result<(String, Option<String>, String)> {
        let mut v = Vec::new();
        for &x in c {
            v.push(if self.is_undef(x) {
                "0u".to_string()
            } else {
                format!("uint({})", self.val(x)?)
            });
        }
        let v: [String; 4] = fixed(v);
        let t = &h.expr;
        // (coordinate, slice, in-bounds condition at mip `lod` -> placeholder {lod})
        Ok(match h.kind {
            ResKind::Texture1D => (
                format!("uint2({}, 0u)", v[0]),
                None,
                format!("{} < {t}.get_width({{lod}})", v[0]),
            ),
            ResKind::Texture1DArray => (
                format!("uint2({}, 0u)", v[0]),
                Some(v[1].clone()),
                format!(
                    "{} < {t}.get_width({{lod}}) && {} < {t}.get_array_size()",
                    v[0], v[1]
                ),
            ),
            ResKind::Texture2D | ResKind::Texture2DMS => (
                format!("uint2({}, {})", v[0], v[1]),
                None,
                format!(
                    "{} < {t}.get_width({{lod}}) && {} < {t}.get_height({{lod}})",
                    v[0], v[1]
                ),
            ),
            ResKind::Texture2DArray | ResKind::Texture2DMSArray => (
                format!("uint2({}, {})", v[0], v[1]),
                Some(v[2].clone()),
                format!(
                    "{} < {t}.get_width({{lod}}) && {} < {t}.get_height({{lod}}) && {} < {t}.get_array_size()",
                    v[0], v[1], v[2]
                ),
            ),
            ResKind::Texture3D => (
                format!("uint3({}, {}, {})", v[0], v[1], v[2]),
                None,
                format!(
                    "{} < {t}.get_width({{lod}}) && {} < {t}.get_height({{lod}}) && {} < {t}.get_depth({{lod}})",
                    v[0], v[1], v[2]
                ),
            ),
            ResKind::TypedBuffer => (v[0].clone(), None, format!("{} < {t}.get_width()", v[0])),
            k => return unsupported(format!("texel access to a {k:?}")),
        })
    }

    pub(super) fn texture_load(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        let scalar = tex_scalar(h.comp);
        let ms = matches!(h.kind, ResKind::Texture2DMS | ResKind::Texture2DMSArray);
        let uav = h.class == ResClass::Uav;
        let (coord, slice, cond) = self.int_coords(&h, argslice(args, 3, 6)?)?;
        let mip = if uav || ms || self.is_undef(argv(args, 2)?) {
            "0u".to_string()
        } else {
            format!("uint({})", self.val(argv(args, 2)?)?)
        };
        let off = if uav {
            None
        } else {
            self.offsets(&h, argslice(args, 6, 9)?)?
        };
        let coord = match off {
            Some(o) => {
                let n = if coord.starts_with("uint3") { 3 } else { 2 };
                format!("uint{n}(int{n}({coord}) + {o})")
            }
            None => coord,
        };
        let t = &h.expr;
        let mut cond = cond.replace("{lod}", if ms || uav { "" } else { &mip });
        if !ms && !uav {
            cond = format!("{mip} < {t}.get_num_mip_levels() && {cond}");
        }
        // MslOpt::HWLD (only effective where the executor's self-test proved it): an SRV read
        // takes the raw coordinate, mip, slice and sample, since the GPU already returns D3D's
        // out-of-range value
        let hw = self.hw_reads(&h);
        if hw {
            let mut a = vec![coord];
            a.extend(slice);
            if ms {
                a.push(format!("uint({})", self.val(argv(args, 2)?)?));
            } else {
                a.push(mip);
            }
            let read = if h.depth {
                format!("float4({t}.read({}), 0.0f, 0.0f, 1.0f)", a.join(", "))
            } else if is_wide(h.kind, h.comp) {
                self.helper(super::typed::VMM_WIDE);
                format!("vmm_wide({t}.read({}))", a.join(", "))
            } else {
                format!("{t}.read({})", a.join(", "))
            };
            return self.resret(r, ty, &read, if h.depth { "float" } else { scalar });
        }
        // MslOpt::SPECLOAD: the texel is read at the coordinate (offset included), mip, slice and
        // sample clamped into the texture, and D3D's zero is selected when the request is out
        // of range, so no branch wraps the read
        let spec = self.spec_reads(&h);
        let (coord, slice, mip) = if spec {
            let mipc = if ms || uav {
                String::new()
            } else {
                format!("min({mip}, max({t}.get_num_mip_levels(), 1u) - 1u)")
            };
            let (w, hh, d) = (
                format!("{t}.get_width({mipc})"),
                format!("{t}.get_height({mipc})"),
                format!("{t}.get_depth({mipc})"),
            );
            let clamped = if h.kind == ResKind::TypedBuffer {
                cond = format!("{coord} < {w} && {cond}");
                format!("min({coord}, max({w}, 1u) - 1u)")
            } else {
                let dims = match h.kind {
                    ResKind::Texture1D | ResKind::Texture1DArray => format!("uint2({w}, 1u)"),
                    ResKind::Texture3D => format!("uint3({w}, {hh}, {d})"),
                    _ => format!("uint2({w}, {hh})"),
                };
                cond = format!("all({coord} < {dims}) && {cond}");
                format!("min({coord}, max({dims}, 1u) - 1u)")
            };
            let slice = slice.map(|s| format!("min({s}, max({t}.get_array_size(), 1u) - 1u)"));
            (clamped, slice, mipc)
        } else {
            (coord, slice, mip)
        };
        let mut a = vec![coord];
        if let Some(s) = slice {
            a.push(s);
        }
        if ms {
            let s = format!("uint({})", self.val(argv(args, 2)?)?);
            if spec {
                cond = format!("{s} < {t}.get_num_samples() && {cond}");
                a.push(format!("min({s}, max({t}.get_num_samples(), 1u) - 1u)"));
            } else {
                a.push(s);
            }
        } else if !uav {
            a.push(mip);
        }
        let read = if h.depth {
            format!("float4({t}.read({}), 0.0f, 0.0f, 1.0f)", a.join(", "))
        } else if is_wide(h.kind, h.comp) {
            // the DXIL pair (lo, hi) of the 64-bit texel
            self.helper(super::typed::VMM_WIDE);
            format!("vmm_wide({t}.read({}))", a.join(", "))
        } else {
            format!("{t}.read({})", a.join(", "))
        };
        // D3D's out-of-range value: 0 in the format's components, the default (alpha 1) in
        // missing ones
        let oob = if h.depth {
            "float4(0.0f, 0.0f, 0.0f, 1.0f)".to_string()
        } else if is_wide(h.kind, h.comp) {
            "uint4(0)".to_string()
        } else {
            self.oob_texel(&h, scalar, ms || uav)
        };
        let e = if spec {
            format!("select({oob}, {read}, {cond})")
        } else {
            format!("(({cond}) ? {read} : {oob})")
        };
        self.resret(r, ty, &e, if h.depth { "float" } else { scalar })
    }

    pub(super) fn texture_store(&mut self, args: &[ValueId]) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.class != ResClass::Uav {
            return malformed("textureStore to a non-UAV");
        }
        let scalar = tex_scalar(h.comp);
        let (coord, slice, cond) = self.int_coords(&h, argslice(args, 2, 5)?)?;
        let cond = cond.replace("{lod}", "");
        let mut vals = Vec::new();
        for &x in argslice(args, 5, 9)? {
            vals.push(if self.is_undef(x) {
                format!("{scalar}(0)")
            } else {
                format!("{scalar}({})", self.val(x)?)
            });
        }
        let texel = if is_wide(h.kind, h.comp) {
            // (lo, hi, ..) -> the 64-bit texel
            let (lo, hi) = match vals.as_slice() {
                [lo, hi, ..] => (lo, hi),
                _ => return malformed("64-bit texture store without two words"),
            };
            format!("ulong4(ulong({lo}) | (ulong({hi}) << 32))")
        } else {
            format!("{scalar}4({})", vals.join(", "))
        };
        let mut a = vec![texel, coord];
        if let Some(s) = slice {
            a.push(s);
        }
        let t = &h.expr;
        self.line(&format!("if ({cond}) {{ {t}.write({}); }}", a.join(", ")));
        Ok(())
    }

    pub(super) fn get_dimensions(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        let t = h.expr.clone();
        let mip = if self.is_undef(argv(args, 2)?) {
            "0u".to_string()
        } else {
            format!("uint({})", self.val(argv(args, 2)?)?)
        };
        let uav = h.class == ResClass::Uav;
        let mips = if uav {
            "0u".to_string()
        } else {
            format!("{t}.get_num_mip_levels()")
        };
        let lod = if uav { String::new() } else { mip.clone() };
        let w = format!("{t}.get_width({lod})");
        let hh = format!("{t}.get_height({lod})");
        let parts: [String; 4] = match h.kind {
            ResKind::Texture1D => [w, "0u".into(), "0u".into(), mips],
            ResKind::Texture1DArray => [w, format!("{t}.get_array_size()"), "0u".into(), mips],
            ResKind::Texture2D | ResKind::TextureCube => [w, hh, "0u".into(), mips],
            ResKind::Texture2DArray | ResKind::TextureCubeArray => {
                [w, hh, format!("{t}.get_array_size()"), mips]
            }
            ResKind::Texture3D => [w, hh, format!("{t}.get_depth({lod})"), mips],
            ResKind::Texture2DMS => [
                format!("{t}.get_width()"),
                format!("{t}.get_height()"),
                "0u".into(),
                format!("{t}.get_num_samples()"),
            ],
            ResKind::Texture2DMSArray => [
                format!("{t}.get_width()"),
                format!("{t}.get_height()"),
                format!("{t}.get_array_size()"),
                format!("{t}.get_num_samples()"),
            ],
            ResKind::TypedBuffer => [
                format!("{t}.get_width()"),
                "0u".into(),
                "0u".into(),
                "0u".into(),
            ],
            ResKind::RawBuffer | ResKind::StructuredBuffer => {
                let bytes = self.buffer_bytes(&h);
                let w = if h.kind == ResKind::StructuredBuffer && h.stride > 0 {
                    format!("({bytes}) / {}u", h.stride)
                } else {
                    bytes
                };
                [w, "0u".into(), "0u".into(), "0u".into()]
            }
            k => return unsupported(format!("getDimensions of a {k:?}")),
        };
        let r = r.ok_or_else(|| Error::Malformed("getDimensions result".into()))?;
        let name = self.def(r, ty)?;
        let st = self.msl_ty(ty)?;
        self.line(&format!(
            "{name} = {st}{{uint({}), uint({}), uint({}), uint({})}};",
            parts[0], parts[1], parts[2], parts[3]
        ));
        Ok(())
    }

    pub(super) fn calculate_lod(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        let s = self.handle(argv(args, 2)?)?;
        let mut v = Vec::new();
        for &x in argslice(args, 3, 6)? {
            v.push(if self.is_undef(x) {
                "0.0f".to_string()
            } else {
                self.val(x)?
            });
        }
        let v: [String; 3] = fixed(v);
        let coord = match h.kind {
            ResKind::Texture1D | ResKind::Texture1DArray => format!("float2({}, 0.5f)", v[0]),
            ResKind::Texture2D | ResKind::Texture2DArray => format!("float2({}, {})", v[0], v[1]),
            _ => format!("float3({}, {}, {})", v[0], v[1], v[2]),
        };
        let clamped = self.const_int(argv(args, 6)?).unwrap_or(1) != 0;
        let f = if clamped {
            "calculate_clamped_lod"
        } else {
            "calculate_unclamped_lod"
        };
        self.assign(r, ty, &format!("{}.{f}({}, {coord})", h.expr, s.expr))
    }

    // ---- buffers ----

    /// The byte size of a raw / structured buffer.
    pub(super) fn buffer_bytes(&self, h: &Handle) -> String {
        match &h.size {
            Some(s) => s.clone(),
            None => format!("({}.get_width() * 4u)", h.expr),
        }
    }

    /// A 32-bit word load at a 64-bit byte address (bounds-checked; 0 out of range). Byte
    /// addresses are `ulong` so `index * stride + offset` and `+ 4` cannot wrap past the check.
    /// MslOpt::SPECLOAD reads of h: bound handles of the slot models, where an empty or
    /// unbound view still has a resource behind it (the executor's dummy buffer and textures),
    /// and root constants (clamped to their count). In the root model, heap records (a null
    /// descriptor is va 0 or a nil texture) and root descriptors (a bare address: a CBV's
    /// clamped row would still be up to 64 KiB past it) keep the branch, which never touches
    /// memory out of range.
    fn spec_reads(&self, h: &Handle) -> bool {
        self.opts.msl.has(MslOpt::SPECLOAD) && Self::slot_read(self.opts, h)
    }

    /// Whether a read of h may run unguarded: a bound slot-model handle or a root constant
    /// (root-model heap records and root descriptors keep their guard: a null descriptor there
    /// is no resource at all).
    fn slot_read(opts: &super::Options, h: &Handle) -> bool {
        (h.root_constants.is_some() || !matches!(opts.binding, super::Binding::Root(_)))
            && h.heap.is_none()
            && h.size.as_deref() != Some("0xFFFFFFFFu")
    }

    /// MslOpt::HWLD for a texture load from h: SRVs only (typed UAV reads keep their guard),
    /// on the handles [`Self::slot_read`] allows.
    fn hw_reads(&self, h: &Handle) -> bool {
        self.opts.msl.has(MslOpt::HWLD) && h.class == ResClass::Srv && Self::slot_read(self.opts, h)
    }

    /// The out-of-range texel of a guarded load whose format the shader does not know: a float
    /// texture's alpha default comes from a sample outside it with a clamp_to_zero sampler
    /// (Metal: (0,0,0,0) with alpha, (0,0,0,1) without); multisample, buffer, UAV and integer
    /// views read all zero.
    fn oob_texel(&mut self, h: &Handle, scalar: &str, no_sample: bool) -> String {
        if scalar != "float" || no_sample || h.kind == ResKind::TypedBuffer {
            return format!("{scalar}4(0)");
        }
        let coord = if h.kind == ResKind::Texture3D {
            "float3(-1.0f)"
        } else {
            "float2(-1.0f)"
        };
        let slice = if matches!(h.kind, ResKind::Texture1DArray | ResKind::Texture2DArray) {
            ", 0u"
        } else {
            ""
        };
        self.helper(VMM_CLAMP0);
        format!(
            "float4(0.0f, 0.0f, 0.0f, {}.sample(vmm_clamp0, {coord}{slice}, level(0.0f)).w)",
            h.expr
        )
    }

    /// With MslOpt::SPECLOAD ([`Self::spec_reads`]) the word is read at its index clamped into
    /// the view and D3D's zero is selected, so no branch wraps the read (a zero-word view reads
    /// word 0 of its binding).
    fn word_load(&self, h: &Handle, addr: &str) -> String {
        if !self.spec_reads(h) {
            return format!(
                "({} ? {} : 0u)",
                self.word_in_range(h, addr),
                self.word_read(h, addr)
            );
        }
        let read = if h.size.is_some() {
            format!(
                "{}[min(uint(({addr}) >> 2), max(uint({} >> 2), 1u) - 1u)]",
                h.expr,
                self.buffer_bytes(h)
            )
        } else {
            format!(
                "{0}.read(min(uint(({addr}) >> 2), max({0}.get_width(), 1u) - 1u)).x",
                h.expr
            )
        };
        format!("select(0u, {read}, {})", self.word_in_range(h, addr))
    }

    /// Whether the 32-bit word at byte address `addr` lies inside the view.
    fn word_in_range(&self, h: &Handle, addr: &str) -> String {
        if h.size.is_some() {
            format!("(({addr}) + 4ul <= ulong({}))", self.buffer_bytes(h))
        } else {
            format!("((({addr}) >> 2) < ulong({}.get_width()))", h.expr)
        }
    }

    /// The 32-bit word at byte address `addr`, unchecked ([`Self::word_in_range`] first).
    fn word_read(&self, h: &Handle, addr: &str) -> String {
        if h.size.is_some() {
            format!("{}[uint(({addr}) >> 2)]", h.expr)
        } else {
            format!("{}.read(uint(({addr}) >> 2)).x", h.expr)
        }
    }

    pub(super) fn buffer_load(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        op: u32,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.kind == ResKind::TypedBuffer {
            let scalar = tex_scalar(h.comp);
            let i = format!("uint({})", self.val(argv(args, 2)?)?);
            let e = self.typed_buffer_read(&h, &i, scalar);
            return self.resret(r, ty, &e, scalar);
        }
        // raw / structured
        let addr = self.byte_address(&h, argv(args, 2)?, argv(args, 3)?)?;
        let Type::Struct { elems, .. } = self.ty(ty).clone() else {
            return malformed("ResRet");
        };
        let et = *elems
            .first()
            .ok_or_else(|| Error::Malformed("ResRet".into()))?;
        let mask = if op == ops::RAW_BUFFER_LOAD {
            self.const_int(argv(args, 4)?).unwrap_or(15) as u32
        } else {
            15
        };
        let r = r.ok_or_else(|| Error::Malformed("load result".into()))?;
        let name = self.def(r, ty)?;
        let a = format!("vmm_a{r}");
        self.locals.push(format!("ulong {a};"));
        self.line(&format!("{a} = {addr};"));
        let mut parts = Vec::new();
        let ett = self.msl_ty(et)?;
        for k in 0..4u32 {
            if mask & (1 << k) == 0 {
                parts.push(self.zero(et)?);
                continue;
            }
            let p = match self.ty(et) {
                Type::Float => format!(
                    "as_type<float>({})",
                    self.word_load(&h, &format!("{a} + {}ul", k.saturating_mul(4)))
                ),
                Type::Int(32) => self.word_load(&h, &format!("{a} + {}ul", k.saturating_mul(4))),
                Type::Half | Type::Int(16) => {
                    let w =
                        self.word_load(&h, &format!("(({a} + {}ul) & ~3ul)", k.saturating_mul(2)));
                    format!(
                        "as_type<{ett}2>({w})[uint(({a} + {}ul) >> 1) & 1u]",
                        k.saturating_mul(2)
                    )
                }
                Type::Int(64) => {
                    // the whole element or 0 (D3D robust access: an element straddling
                    // the view's end reads 0, not its low word); the high word is the
                    // later one, so its check covers both
                    let lo = format!("{a} + {}ul", k.saturating_mul(8));
                    let hi = format!("{a} + {}ul", k.saturating_mul(8).saturating_add(4));
                    format!(
                        "({} ? as_type<ulong>(uint2({}, {})) : 0ul)",
                        self.word_in_range(&h, &hi),
                        self.word_read(&h, &lo),
                        self.word_read(&h, &hi)
                    )
                }
                _ => return unsupported("raw buffer load type"),
            };
            parts.push(p);
        }
        for _ in 4..elems.len() {
            parts.push("0xFFFFFFFFu".into());
        }
        let st = self.msl_ty(ty)?;
        // Buffers (a pointer and a byte size): when the whole load is in range, one check and
        // plain loads of consecutive words (which the compiler can merge), else the per-word
        // checks above (a load straddling the end reads 0 past it).
        let words = 32u32.saturating_sub((mask & 15).leading_zeros());
        if h.size.is_some() && words >= 2 && matches!(self.ty(et), Type::Float | Type::Int(32)) {
            let bytes = self.buffer_bytes(&h);
            let b = h.expr.clone();
            let float = matches!(self.ty(et), Type::Float);
            let mut fast = Vec::new();
            for k in 0..4u32 {
                fast.push(if mask & (1 << k) == 0 {
                    self.zero(et)?
                } else if float {
                    format!("as_type<float>({b}[vmm_w + {k}u])")
                } else {
                    format!("{b}[vmm_w + {k}u]")
                });
            }
            for _ in 4..elems.len() {
                fast.push("0xFFFFFFFFu".into());
            }
            self.line(&format!(
                "if ({a} + {}ul <= ulong({bytes})) {{ uint vmm_w = uint({a} >> 2); {name} = {st}{{{}}}; }} else {{ {name} = {st}{{{}}}; }}",
                words.saturating_mul(4),
                fast.join(", "),
                parts.join(", ")
            ));
            return Ok(());
        }
        self.line(&format!("{name} = {st}{{{}}};", parts.join(", ")));
        Ok(())
    }

    fn byte_address(&mut self, h: &Handle, index: ValueId, offset: ValueId) -> Result<String> {
        let i = self.val(index)?;
        Ok(match h.kind {
            ResKind::StructuredBuffer => {
                let o = if self.is_undef(offset) {
                    "0u".to_string()
                } else {
                    self.val(offset)?
                };
                format!(
                    "static_cast<ulong>(uint({i})) * {}ul + static_cast<ulong>(uint({o}))",
                    h.stride
                )
            }
            _ => format!("static_cast<ulong>(uint({i}))"),
        })
    }

    pub(super) fn buffer_store(&mut self, op: u32, args: &[ValueId]) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.class != ResClass::Uav {
            return malformed("buffer store to a non-UAV");
        }
        if h.kind == ResKind::TypedBuffer {
            let scalar = tex_scalar(h.comp);
            let i = format!("uint({})", self.val(argv(args, 2)?)?);
            let mut vals = Vec::new();
            for &x in argslice(args, 4, 8)? {
                vals.push(if self.is_undef(x) {
                    format!("{scalar}(0)")
                } else {
                    format!("{scalar}({})", self.val(x)?)
                });
            }
            let v4 = format!("{scalar}4({})", vals.join(", "));
            self.typed_buffer_write(&h, &i, scalar, &v4);
            return Ok(());
        }
        let addr = self.byte_address(&h, argv(args, 2)?, argv(args, 3)?)?;
        let mask = self.const_int(argv(args, 8)?).unwrap_or(15) as u32;
        let _ = op;
        let a = format!("vmm_sa{}", self.out.len());
        self.line(&format!("{{ ulong {a} = {addr};"));
        let bytes = self.buffer_bytes(&h);
        for k in 0..4u32 {
            if mask & (1 << k) == 0 {
                continue;
            }
            let v = argv(args, 4usize.saturating_add(k as usize))?;
            let vt = self.type_of(v)?;
            let e = self.val(v)?;
            let b = &h.expr;
            match self.ty(vt) {
                Type::Float | Type::Int(32) => {
                    let w = if matches!(self.ty(vt), Type::Float) {
                        format!("as_type<uint>({e})")
                    } else {
                        e
                    };
                    self.line(&format!(
                        "    if ({a} + {o}ul + 4ul <= ulong({bytes})) {{ {b}[uint(({a} + {o}ul) >> 2)] = {w}; }}",
                        o = k.saturating_mul(4)
                    ));
                }
                Type::Half | Type::Int(16) => {
                    let w = format!("uint(as_type<ushort>({e}))");
                    // a 16-bit store merges into its word atomically (neighbours may store too)
                    self.line(&format!(
                        "    if ((({a} + {o}ul) & ~3ul) + 4ul <= ulong({bytes})) {{ uint vmm_sh = uint(({a} + {o}ul) & 2ul) * 8u; device atomic_uint *vmm_w = (device atomic_uint *)&{b}[uint(({a} + {o}ul) >> 2)]; atomic_fetch_and_explicit(vmm_w, ~(0xFFFFu << vmm_sh), memory_order_relaxed); atomic_fetch_or_explicit(vmm_w, {w} << vmm_sh, memory_order_relaxed); }}",
                        o = k.saturating_mul(2)
                    ));
                }
                Type::Int(64) => {
                    self.line(&format!(
                        "    if ({a} + {o}ul + 8ul <= ulong({bytes})) {{ {b}[uint(({a} + {o}ul) >> 2)] = uint({e}); {b}[uint(({a} + {o}ul) >> 2) + 1u] = uint({e} >> 32); }}",
                        o = k.saturating_mul(8)
                    ));
                }
                _ => return unsupported("raw buffer store type"),
            }
        }
        self.line("}");
        Ok(())
    }

    /// `bufferUpdateCounter(handle, inc)`: increments return the old value, decrements the
    /// new one (D3D's IncrementCounter / DecrementCounter).
    pub(super) fn update_counter(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.class != ResClass::Uav
            || !matches!(h.kind, ResKind::RawBuffer | ResKind::StructuredBuffer)
        {
            return malformed("counter of a non-buffer UAV");
        }
        let ctr = match &h.heap {
            Some((heap, idx)) => format!("((device const VmmRecBuf *){heap})[{idx}].counter"),
            None if h.size.as_deref() == Some("0xFFFFFFFFu") => {
                return unsupported("counters on root UAV descriptors");
            }
            None => format!("{}_ctr", h.expr),
        };
        let inc = self.const_int(argv(args, 2)?).unwrap_or(1) as i8;
        let e = if inc >= 0 {
            format!("atomic_fetch_add_explicit({ctr}, 1u, memory_order_relaxed)")
        } else {
            format!("(atomic_fetch_sub_explicit({ctr}, 1u, memory_order_relaxed) - 1u)")
        };
        self.assign(r, ty, &e)
    }

    pub(super) fn atomic(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        op: u32,
        args: &[ValueId],
    ) -> Result<()> {
        let h = self.handle(argv(args, 1)?)?;
        if h.class != ResClass::Uav {
            return malformed("atomic on a non-UAV");
        }
        let wide = self.int_width(ty) == 64;
        if !wide && self.int_width(ty) != 32 {
            return unsupported("non-32-bit resource atomics");
        }
        let (aop, coords, vals): (Option<i64>, &[ValueId], Vec<ValueId>) =
            if op == ops::ATOMIC_BIN_OP {
                (
                    Some(
                        self.const_int(argv(args, 2)?)
                            .ok_or_else(|| Error::Malformed("atomic op not a constant".into()))?,
                    ),
                    argslice(args, 3, 6)?,
                    vec![argv(args, 6)?],
                )
            } else {
                (
                    None,
                    argslice(args, 2, 5)?,
                    vec![argv(args, 5)?, argv(args, 6)?],
                )
            };
        let signed = matches!(aop, Some(4) | Some(5));
        let at = if signed { "int" } else { "uint" };
        let coords: [ValueId; 3] = fixed(coords.to_vec());
        let vals: [ValueId; 2] = fixed(vals);
        if wide {
            return self.atomic64(r, ty, &h, aop, coords, vals[0]);
        }
        let v0 = self.val(vals[0])?;
        let fname = match aop {
            Some(0) => "fetch_add",
            Some(1) => "fetch_and",
            Some(2) => "fetch_or",
            Some(3) => "fetch_xor",
            Some(4) | Some(6) => "fetch_min",
            Some(5) | Some(7) => "fetch_max",
            Some(8) => "exchange",
            None => "compare_exchange",
            _ => return malformed("atomic op"),
        };
        let r = r.ok_or_else(|| Error::Malformed("atomic result".into()))?;
        let name = self.def(r, ty)?;
        match h.kind {
            ResKind::RawBuffer | ResKind::StructuredBuffer => {
                let addr = if h.kind == ResKind::StructuredBuffer {
                    let i = self.val(coords[0])?;
                    let o = if self.is_undef(coords[1]) {
                        "0u".to_string()
                    } else {
                        self.val(coords[1])?
                    };
                    format!(
                        "static_cast<ulong>(uint({i})) * {}ul + static_cast<ulong>(uint({o}))",
                        h.stride
                    )
                } else {
                    format!("static_cast<ulong>(uint({}))", self.val(coords[0])?)
                };
                let bytes = self.buffer_bytes(&h);
                let b = &h.expr;
                let p = format!("(device atomic_{at} *)&{b}[uint(({addr}) >> 2)]");
                self.line(&format!("{name} = 0u;"));
                if fname == "compare_exchange" {
                    let v1 = self.val(vals[1])?;
                    self.line(&format!(
                        "if (({addr}) + 4ul <= ulong({bytes})) {{ uint vmm_e = {v0}; while (!atomic_compare_exchange_weak_explicit((device atomic_uint *)&{b}[uint(({addr}) >> 2)], &vmm_e, {v1}, memory_order_relaxed, memory_order_relaxed) && vmm_e == {v0}) {{}} {name} = vmm_e; }}"
                    ));
                } else {
                    self.line(&format!(
                        "if (({addr}) + 4ul <= ulong({bytes})) {{ {name} = uint(atomic_{fname}_explicit({p}, {at}({v0}), memory_order_relaxed)); }}"
                    ));
                }
            }
            ResKind::TypedBuffer
            | ResKind::Texture1D
            | ResKind::Texture2D
            | ResKind::Texture2DArray
            | ResKind::Texture3D
            | ResKind::Texture1DArray => {
                // a heap record of a typed buffer in the address path (typed.rs)
                let addr = if h.kind == ResKind::TypedBuffer {
                    let i = format!("uint({})", self.val(coords[0])?);
                    Self::typed_buffer_atomic_ptr(&h, &i, at)
                        .map(|(g, p)| (g, p, format!("{}.stride != 0u", h.heap_rec())))
                } else {
                    None
                };
                if let Some((guard, p, on)) = &addr {
                    self.line(&format!("{name} = 0u;"));
                    let e = if fname == "compare_exchange" {
                        let v1 = self.val(vals[1])?;
                        format!(
                            "{at} vmm_e = {at}({v0}); while (!atomic_compare_exchange_weak_explicit({p}, &vmm_e, {at}({v1}), memory_order_relaxed, memory_order_relaxed) && vmm_e == {at}({v0})) {{}} {name} = uint(vmm_e);"
                        )
                    } else {
                        format!(
                            "{name} = uint(atomic_{fname}_explicit({p}, {at}({v0}), memory_order_relaxed));"
                        )
                    };
                    self.line(&format!("if ({on}) {{ if ({guard}) {{ {e} }} }} else {{"));
                }
                let (coord, slice, cond) = self.int_coords(&h, &coords)?;
                let cond = cond.replace("{lod}", "");
                let t = &h.expr;
                let mut a = vec![coord];
                if let Some(s) = slice {
                    a.push(s);
                }
                self.line(&format!("{name} = 0u;"));
                if fname == "compare_exchange" {
                    let v1 = self.val(vals[1])?;
                    self.line(&format!(
                        "if ({cond}) {{ {at}4 vmm_e = {at}4({at}({v0})); while (!{t}.atomic_compare_exchange_weak({}, &vmm_e, {at}4({at}({v1}))) && vmm_e.x == {at}({v0})) {{}} {name} = uint(vmm_e.x); }}",
                        a.join(", ")
                    ));
                } else {
                    a.push(format!("{at}4({at}({v0}))"));
                    let f = fname;
                    self.line(&format!(
                        "if ({cond}) {{ {name} = uint({t}.atomic_{f}({}).x); }}",
                        a.join(", ")
                    ));
                }
                if addr.is_some() {
                    self.line("}");
                }
            }
            k => return unsupported(format!("atomics on a {k:?}")),
        }
        Ok(())
    }
}

fn arr(t: &str, n: u32) -> String {
    if n > 1 {
        format!("array<{t}, {n}>")
    } else {
        t.to_string()
    }
}

/// The Metal texture type of a resource kind.
/// Slot model: the hidden counter of raw / structured UAV u# (Append / Consume,
/// IncrementCounter) is a `device atomic_uint *` at `[[buffer(UAV_COUNTER_SLOT_BASE + #)]]`.
pub const UAV_COUNTER_SLOT_BASE: u32 = vmmate_dxbc::msl::bindidx::UAV_COUNTER_BASE;

/// `v` as an array of N (padded with defaults; callers pass at least N elements).
fn fixed<T: Default + Clone, const N: usize>(v: Vec<T>) -> [T; N] {
    let mut out: [T; N] = std::array::from_fn(|_| T::default());
    for (o, x) in out.iter_mut().zip(v) {
        *o = x;
    }
    out
}

/// `args[a..b]`.
fn argslice(args: &[ValueId], a: usize, b: usize) -> Result<&[ValueId]> {
    args.get(a..b)
        .ok_or_else(|| Error::Malformed("missing dx.op arguments".into()))
}

pub(super) fn texture_type(k: ResKind, scalar: &str, depth: bool, access: &str) -> Result<String> {
    let acc = if access.is_empty() {
        String::new()
    } else {
        format!(", {access}")
    };
    if depth {
        let base = match k {
            ResKind::Texture2D | ResKind::Texture1D => "depth2d",
            ResKind::Texture2DArray | ResKind::Texture1DArray => "depth2d_array",
            ResKind::TextureCube => "depthcube",
            ResKind::TextureCubeArray => "depthcube_array",
            _ => return unsupported(format!("comparison sampling of a {k:?}")),
        };
        return Ok(format!("{base}<float{acc}>"));
    }
    let base = match k {
        ResKind::Texture1D | ResKind::Texture2D => "texture2d",
        ResKind::Texture1DArray | ResKind::Texture2DArray => "texture2d_array",
        ResKind::Texture2DMS => "texture2d_ms",
        ResKind::Texture2DMSArray => "texture2d_ms_array",
        ResKind::Texture3D => "texture3d",
        ResKind::TextureCube => "texturecube",
        ResKind::TextureCubeArray => "texturecube_array",
        ResKind::TypedBuffer => "texture_buffer",
        k => return unsupported(format!("texture kind {k:?}")),
    };
    let _ = write!(String::new(), "");
    Ok(format!("{base}<{scalar}{acc}>"))
}

/// Rows (16 bytes) a constant buffer declares, as bound and read without a check: at most
/// D3D's 4096 (64 KiB). The size comes from the shader's metadata (the app's); the
/// executor binds at most 64 KiB, so a larger declaration must not widen unchecked reads.
pub(crate) fn cb_declared_rows(cb_size: u32) -> u32 {
    cb_size.div_ceil(16).clamp(1, 4096)
}

#[cfg(test)]
mod tests {
    use super::{HANDLE_WALK_CAP, HandleDef, may_reach_heap};
    use crate::ir::ValueId;
    use std::collections::HashMap;

    fn walk(defs: &[(ValueId, HandleDef)], start: ValueId) -> bool {
        let m: HashMap<ValueId, HandleDef> = defs.iter().cloned().collect();
        may_reach_heap(start, |v| m.get(&v).cloned().unwrap_or(HandleDef::Unknown))
    }

    #[test]
    fn bound_handles_through_annotations_and_merges_are_not_heap_views() {
        use HandleDef::*;
        let d = [
            (1, Bound),
            (2, Through(1)),
            (3, Bound),
            (4, Merge(vec![2, 3])),
            (5, Through(4)),
        ];
        assert!(!walk(&d, 5));
        // a select arm of the same bound handle twice
        assert!(!walk(&[(1, Bound), (2, Merge(vec![1, 1]))], 2));
    }

    #[test]
    fn a_heap_view_on_any_merged_path_is_found() {
        use HandleDef::*;
        // phi(bound, annotate(heap))
        let d = [
            (1, Bound),
            (2, Heap),
            (3, Through(2)),
            (4, Merge(vec![1, 3])),
        ];
        assert!(walk(&d, 4));
        // select(select(bound, bound), annotate(heap)) behind an annotation
        let d = [
            (1, Bound),
            (2, Bound),
            (3, Merge(vec![1, 2])),
            (4, Heap),
            (5, Through(4)),
            (6, Merge(vec![3, 5])),
            (7, Through(6)),
        ];
        assert!(walk(&d, 7));
    }

    #[test]
    fn phi_cycles_end_and_unknown_defs_count_as_heap_views() {
        use HandleDef::*;
        // a loop phi: %4 = phi [%1, entry], [%5, loop]; %5 = annotate %4
        let d = [(1, Bound), (4, Merge(vec![1, 5])), (5, Through(4))];
        assert!(!walk(&d, 5));
        let d = [
            (1, Heap),
            (4, Merge(vec![9, 5])),
            (5, Through(4)),
            (9, Through(1)),
        ];
        assert!(walk(&d, 5));
        // an argument, constant or unclassified op
        assert!(walk(&[(1, Bound), (2, Merge(vec![1, 3]))], 2));
    }

    #[test]
    fn the_walk_gives_up_as_a_heap_view_past_its_cap() {
        let n = (HANDLE_WALK_CAP + 2) as ValueId;
        let mut d: Vec<(ValueId, HandleDef)> =
            (1..n).map(|v| (v, HandleDef::Through(v + 1))).collect();
        d.push((n, HandleDef::Bound));
        assert!(walk(&d, 1));
        // a short chain of the same shape resolves
        let d = [(1, HandleDef::Through(2)), (2, HandleDef::Bound)];
        assert!(!walk(&d, 1));
    }
}
