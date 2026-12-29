//! DXBC compute shaders (cs_4_0 to cs_5_0) to AIR (BET-SHADER stage C2).
//!
//! The MSL translator in vmmate-dxbc runs first. It validates the bytecode and fixes the binding
//! table, so the AIR kernel binds exactly as the MSL kernel does (cbuffers at buffer(16 + n), raw
//! and structured UAVs at buffer(UAV_BUFFER_SLOT_BASE + n), their byte sizes at
//! buffer(UAV_SIZES_SLOT)) and the executor binds both alike. Anything this front end does not
//! emit yet returns Fallback, and the caller keeps the MSL text.
//!
//! SSA comes straight from DXBC's structured control flow: every r# component is a scalar i32
//! (float views are bitcasts), if/else joins take a phi per component that differs, a loop header
//! takes a phi per component and opt::simplify removes the trivial ones. Nothing recurses, so a
//! shader's size cannot exhaust a worker's stack.
//!
//! Float operations carry the fast-math flags and use the air.fast_* intrinsics, matching
//! the default MTLCompileOptions (fast math on), which our MSL path also uses.
//! Memory accesses follow D3D's bounds rules: out-of-range loads read 0, stores and atomics are
//! dropped.

use crate::air::{
    self, Access, AddrSpace, AirTarget, AtomicOp, Builtin, KernelArg, KernelSig, TexAccess,
};
use crate::bitcode::BitcodeOptions;
use crate::ir::{
    AttrList, BinOp, BlockId, CastOp, EnumAttr, FastMath, FloatPred, FunctionBuilder, Global,
    IntPred, Linkage, Module, TypeId, Value,
};
use crate::opt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use vmmate_dxbc::msl::{
    self, CBUFFER_SLOT_BASE, TextureKind, Translated, UAV_BUFFER_SLOT_BASE, UAV_COUNTER_SLOT_BASE,
    UavAccess,
};
use vmmate_dxbc::opcodes::reg;
use vmmate_dxbc::program::{self, Index, Instruction, Operand, Select};
use vmmate_dxbc::{Container, ShaderKind};

#[path = "dxbc_isa.rs"]
mod isa;

#[path = "dxbc_tex.rs"]
mod tex;
use tex::{Comp, Shape, Tex};

/// A compute shader as a one-function metallib, with the MSL translation that fixed its
/// bindings (and that is the fallback if Metal refuses the library).
#[derive(Debug, Clone)]
pub struct AirShader {
    pub metallib: Vec<u8>,
    pub msl: Translated,
}

/// Why a shader stays on the MSL path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// The MSL translator refuses it too.
    Refused(String),
    /// Not a compute shader.
    Stage,
    /// Valid, but this front end does not emit it yet.
    Unsupported(String),
    /// The emitted module failed verification or encoding: a bug in this front end.
    Internal(String),
}

impl Fallback {
    /// A short, stable reason for counters (air_fallbacks by reason).
    pub fn reason(&self) -> &str {
        match self {
            Fallback::Refused(_) => "refused",
            Fallback::Stage => "stage",
            Fallback::Unsupported(w) => w,
            Fallback::Internal(_) => "internal",
        }
    }
}

type R<T> = Result<T, Fallback>;

fn unsupported<T>(what: &str) -> R<T> {
    Err(Fallback::Unsupported(what.to_string()))
}

/// Translate a DXBC container holding a compute shader. opts are the executor's MSL options for
/// this shader, so the AIR kernel binds as the MSL kernel it replaces.
pub fn translate(bytes: &[u8], opts: msl::Options, target: &AirTarget) -> R<AirShader> {
    let (m, msl) = air_module(bytes, opts, target)?;
    let metallib =
        air::metallib(&[&m], target, &BitcodeOptions::default()).map_err(Fallback::Internal)?;
    Ok(AirShader { metallib, msl })
}

/// translate for a caller that already holds msl, the MSL translation of bytes (the executor,
/// which translated it for the MSL path): the AIR kernel binds as msl does, and the shader is
/// translated to MSL once. msl is not checked against bytes: the caller must pass the very
/// Translated it got from msl::translate_with(bytes, opts) for this shader with the executor's
/// options, so the kernel's bindings match the MSL kernel it replaces by construction.
pub fn translate_msl(bytes: &[u8], msl: Translated, target: &AirTarget) -> R<AirShader> {
    let ins = compute_program(bytes)?;
    if msl.kind != ShaderKind::Compute {
        return Err(Fallback::Stage);
    }
    let m = module(&ins, &msl, target)?;
    let metallib =
        air::metallib(&[&m], target, &BitcodeOptions::default()).map_err(Fallback::Internal)?;
    Ok(AirShader { metallib, msl })
}

/// The verified AIR module of a compute shader, and the MSL translation that fixed its bindings.
pub fn air_module(bytes: &[u8], opts: msl::Options, target: &AirTarget) -> R<(Module, Translated)> {
    let ins = compute_program(bytes)?;
    let msl = msl::translate_with(bytes, opts).map_err(|e| Fallback::Refused(e.to_string()))?;
    let m = module(&ins, &msl, target)?;
    Ok((m, msl))
}

/// The decoded instructions of a compute shader's program chunk.
fn compute_program(bytes: &[u8]) -> R<Vec<Instruction>> {
    let c = Container::parse(bytes).map_err(|e| Fallback::Refused(e.to_string()))?;
    let prog = c
        .program()
        .ok_or_else(|| Fallback::Refused("no program chunk".into()))?;
    let hdr = vmmate_dxbc::program_header(prog)
        .ok_or_else(|| Fallback::Refused("no program header".into()))?;
    if hdr.kind != ShaderKind::Compute {
        return Err(Fallback::Stage);
    }
    program::decode(prog).map_err(|e| Fallback::Refused(e.to_string()))
}

#[derive(Default)]
struct Decls {
    temps: u32,
    /// cb# -> rows
    cbs: BTreeMap<u32, u32>,
    /// u# -> structure stride (0 = raw)
    uavs: BTreeMap<u32, u32>,
    /// g# -> (words, stride)
    tgsm: BTreeMap<u32, (u32, u32)>,
    /// Immediate constant buffer words (custom data class 3).
    icb: Vec<u32>,
    /// Raw (0) and structured (stride) SRVs t#.
    srvs: BTreeMap<u32, u32>,
    /// x# -> rows
    indexable: BTreeMap<u32, u32>,
    /// u# whose hidden append/consume counter the shader updates.
    counters: BTreeSet<u32>,
    /// The shader has a compare-exchange atomic (it needs an expected-value slot).
    cmpxchg: bool,
}

fn imm_index(o: &Operand, n: usize) -> R<u32> {
    match o.indices.get(n) {
        Some(i) if i.rel.is_none() && i.imm <= u64::from(u32::MAX) => Ok(i.imm as u32),
        _ => unsupported("relative register index"),
    }
}

fn decls(ins: &[Instruction]) -> R<Decls> {
    let mut d = Decls::default();
    let first = |i: &Instruction| i.raw.first().copied().unwrap_or(0);
    let reg0 = |i: &Instruction| {
        i.operands
            .first()
            .ok_or_else(|| Fallback::Refused(format!("{} without a register", i.op.name)))
            .and_then(|o| imm_index(o, 0))
    };
    for i in ins {
        match i.op.name {
            "dcl_temps" => d.temps = first(i).min(4096),
            "dcl_constant_buffer" => {
                let o = i.operands.first();
                let rows = match o.and_then(|o| o.indices.get(1)) {
                    Some(x) if x.rel.is_none() => x.imm.min(4096) as u32,
                    _ => 4096,
                };
                d.cbs.insert(reg0(i)?, rows);
            }
            "dcl_unordered_access_view_raw" => {
                d.uavs.insert(reg0(i)?, 0);
            }
            "dcl_unordered_access_view_structured" => {
                d.uavs.insert(reg0(i)?, first(i));
            }
            "dcl_thread_group_shared_memory_raw" => {
                d.tgsm.insert(reg0(i)?, (first(i) / 4, 0));
            }
            "dcl_thread_group_shared_memory_structured" => {
                let stride = first(i);
                let count = i.raw.get(1).copied().unwrap_or(0);
                d.tgsm
                    .insert(reg0(i)?, (stride.saturating_mul(count) / 4, stride));
            }
            "dcl_thread_group"
            | "dcl_global_flags"
            | "dcl_input"
            | "dcl_resource"
            | "dcl_sampler"
            | "dcl_unordered_access_view_typed" => {}
            "dcl_resource_raw" => {
                d.srvs.insert(reg0(i)?, 0);
            }
            "dcl_resource_structured" => {
                d.srvs.insert(reg0(i)?, first(i));
            }
            "dcl_indexable_temp" => match (i.raw.first(), i.raw.get(1)) {
                (Some(&n), Some(&len)) => {
                    d.indexable.insert(n, len.clamp(1, 4096));
                }
                _ => return Err(Fallback::Refused("dcl_indexable_temp without size".into())),
            },
            "imm_atomic_alloc" | "imm_atomic_consume" => {
                let n = match i.operands.get(1) {
                    Some(o) if o.ty == reg::UNORDERED_ACCESS_VIEW => imm_index(o, 0)?,
                    _ => {
                        return Err(Fallback::Refused(format!(
                            "{} target is not a UAV",
                            i.op.name
                        )));
                    }
                };
                if n >= 8 {
                    return Err(Fallback::Refused(format!(
                        "{} on u{n}: hidden counters exist for u0-u7",
                        i.op.name
                    )));
                }
                d.counters.insert(n);
            }
            "imm_atomic_cmp_exch" | "atomic_cmp_store" => d.cmpxchg = true,
            "customdata" if i.controls == 3 => d.icb = i.raw.clone(),
            "customdata" => {}
            n if n.starts_with("dcl_") => return unsupported(n),
            _ => {}
        }
    }
    Ok(d)
}

/// The AIR module for one compute shader: the entry point and the bindings are the MSL path's.
fn module(ins: &[Instruction], msl: &Translated, target: &AirTarget) -> R<Module> {
    // globallycoherent UAVs are device-coherent only in the MSL route: the AIR
    // emitter's loads and stores are threadgroup-coherent
    if msl.source.contains(vmmate_dxbc::msl::COHERENT_BUFFER)
        || msl.source.contains(vmmate_dxbc::msl::COHERENT_TEXTURE)
    {
        return Err(Fallback::Refused(
            "globallycoherent UAVs (VMMATE_SHADER_COHERENT): MSL route".into(),
        ));
    }
    let d = decls(ins)?;
    let res = &msl.resources;
    let mut m = air::new_module(target, "dxbc.metal");
    for o in [
        "air.compile.denorms_disable",
        if target.safe_math {
            "air.compile.fast_math_disable"
        } else {
            "air.compile.fast_math_enable"
        },
        "air.compile.framebuffer_fetch_enable",
    ] {
        let s = m.md_string(o);
        let n = m.md_tuple(&[s]);
        m.add_named_md("air.compile_options", n);
    }
    let i32t = m.i32();
    let v4i = m.vector(4, i32t);
    let mut args = Vec::new();
    let mut cb_arg = BTreeMap::new();
    for &n in d.cbs.keys() {
        cb_arg.insert(n, args.len() as u32);
        args.push(KernelArg::Buffer {
            name: format!("cb{n}"),
            elem: v4i,
            type_name: "uint4".into(),
            addrspace: AddrSpace::Constant,
            access: Access::Read,
            location: CBUFFER_SLOT_BASE + n,
        });
    }
    let mut uav_arg = BTreeMap::new();
    for &n in d.uavs.keys() {
        uav_arg.insert(n, args.len() as u32);
        args.push(KernelArg::Buffer {
            name: format!("u{n}"),
            elem: i32t,
            type_name: "uint".into(),
            addrspace: AddrSpace::Device,
            access: Access::ReadWrite,
            location: UAV_BUFFER_SLOT_BASE + n,
        });
    }
    let sizes_arg = if d.uavs.is_empty() && res.srv_buffers.is_empty() {
        None
    } else {
        let Some(location) = res.uav_sizes_slot else {
            return Err(Fallback::Internal("buffers without a sizes slot".into()));
        };
        args.push(KernelArg::Buffer {
            name: "uav_sizes".into(),
            elem: i32t,
            type_name: "uint".into(),
            addrspace: AddrSpace::Constant,
            access: Access::Read,
            location,
        });
        Some(args.len() as u32 - 1)
    };
    let mut counter_arg = BTreeMap::new();
    for &n in &d.counters {
        counter_arg.insert(n, args.len() as u32);
        args.push(KernelArg::Buffer {
            name: format!("uc{n}"),
            elem: i32t,
            type_name: "uint".into(),
            addrspace: AddrSpace::Device,
            access: Access::ReadWrite,
            location: UAV_COUNTER_SLOT_BASE + n,
        });
    }
    let mut srv_arg = BTreeMap::new();
    for b in &res.srv_buffers {
        srv_arg.insert(b.register, (args.len() as u32, b.slot));
        args.push(KernelArg::Buffer {
            name: format!("t{}", b.register),
            elem: i32t,
            type_name: "uint".into(),
            addrspace: AddrSpace::Device,
            access: Access::Read,
            location: b.slot,
        });
    }
    let mut tex = BTreeMap::new();
    for b in &res.textures {
        let words = matches!(
            b.kind,
            TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. }
        );
        let Some(shape) = (if words {
            Some(Shape::Buffer)
        } else {
            Shape::of(b.kind)
        }) else {
            continue;
        };
        let t = Tex {
            arg: args.len() as u32,
            shape,
            depth: b.depth,
            comp: if words {
                Comp::U
            } else {
                Comp::of(b.component)
            },
            access: if shape == Shape::Buffer {
                TexAccess::Read
            } else {
                TexAccess::Sample
            },
        };
        args.push(t.kernel_arg(&mut m, format!("t{}", b.register), b.slot));
        tex.insert(b.register, t);
    }
    let mut utex = BTreeMap::new();
    for b in &res.uavs {
        let Some(shape) = Shape::of(b.kind) else {
            continue;
        };
        let t = Tex {
            arg: args.len() as u32,
            shape,
            depth: false,
            comp: Comp::of(b.component),
            access: match b.access {
                UavAccess::Read => TexAccess::Read,
                UavAccess::Write => TexAccess::Write,
                UavAccess::ReadWrite => TexAccess::ReadWrite,
            },
        };
        args.push(t.kernel_arg(&mut m, format!("u{}", b.register), b.slot));
        utex.insert(b.register, t);
    }
    let mut samp = BTreeMap::new();
    for b in &res.samplers {
        samp.insert(b.register, args.len() as u32);
        args.push(KernelArg::Sampler {
            name: format!("s{}", b.register),
            location: b.slot,
        });
    }
    let builtin_arg = args.len() as u32;
    for b in [
        Builtin::ThreadPositionInGrid,
        Builtin::ThreadgroupPositionInGrid,
        Builtin::ThreadPositionInThreadgroup,
        Builtin::ThreadIndexInThreadgroup,
    ] {
        args.push(KernelArg::Builtin(b));
    }
    let mut tgsm = BTreeMap::new();
    for (&n, &(words, stride)) in &d.tgsm {
        let g = air::threadgroup_array(&mut m, &format!("g{n}"), i32t, u64::from(words.max(1)), 4);
        tgsm.insert(n, (g, words, stride));
    }
    let icb = (!d.icb.is_empty()).then(|| {
        let rows: Vec<Value> = d
            .icb
            .chunks(4)
            .map(|w| {
                let e: Vec<Value> = (0..4)
                    .map(|k| m.const_u32(w.get(k).copied().unwrap_or(0)))
                    .collect();
                m.const_aggregate(v4i, &e)
            })
            .collect();
        let ty = m.array(rows.len() as u64, v4i);
        let init = match m.const_aggregate(ty, &rows) {
            Value::Const(c) => Some(c),
            _ => None,
        };
        let g = m.add_global(Global {
            name: "icb".into(),
            ty,
            addrspace: AddrSpace::Constant as u32,
            constant: true,
            init,
            linkage: Linkage::Internal,
            align: Some(16),
            unnamed_addr: true,
        });
        (g, rows.len() as u32)
    });
    let f = air::define_kernel(
        &mut m,
        &KernelSig {
            name: msl.entry.to_string(),
            args,
            ..Default::default()
        },
    );
    let f32t = m.float();
    let i64t = m.i64();
    let zero = m.const_u32(0);
    let regs = vec![zero; d.temps as usize * 4];
    let mut b = m.builder(f);
    let entry_block = b.add_block("entry");
    b.position_at_end(entry_block);
    let mut tx = Tx {
        b,
        d,
        regs,
        live: true,
        frames: Vec::new(),
        bits_to_f: HashMap::new(),
        local_f: HashMap::new(),
        cb_arg,
        uav_arg,
        sizes_arg,
        srv_arg,
        tex,
        utex,
        samp,
        counter_arg,
        builtin_arg,
        read_sampler: target.air_version >= (2, 8, 0),
        spec: msl.specload,
        fm: if target.safe_math {
            FastMath::NONE
        } else {
            FastMath::FAST
        },
        hw: msl.hwld,
        tgsm,
        icb,
        xregs: BTreeMap::new(),
        scratch: None,
        i32t,
        i64t,
        f32t,
    };
    tx.alloc_locals();
    for i in ins {
        tx.ins(i)?;
    }
    if !tx.frames.is_empty() {
        return Err(Fallback::Refused("unbalanced control flow".into()));
    }
    if tx.live {
        tx.b.ret(None);
    } else {
        tx.b.unreachable();
    }
    drop(tx);
    opt::simplify(&mut m, f);
    m.verify().map_err(|e| Fallback::Internal(e.join("; ")))?;
    Ok(m)
}

enum Frame {
    If {
        else_block: BlockId,
        merge: BlockId,
        snapshot: Vec<Value>,
        entry_live: bool,
        then_end: Option<(BlockId, Vec<Value>)>,
        in_else: bool,
    },
    Loop {
        header: BlockId,
        exit: BlockId,
        phis: Option<Vec<Value>>,
        breaks: Vec<(BlockId, Vec<Value>)>,
    },
    Switch(Box<isa::SwitchFrame>),
}

#[derive(Clone, Copy)]
enum Mem {
    Uav(u32),
    Tgsm(u32),
    /// A raw/structured SRV read as a device buffer.
    Srv(u32),
    /// A raw/structured SRV without a buffer slot, read as a texture_buffer<uint> (the MSL path's
    /// fallback when the counters and raw UAVs take the free buffer slots).
    SrvTex(u32),
}

struct Tx<'m> {
    b: FunctionBuilder<'m>,
    d: Decls,
    regs: Vec<Value>,
    live: bool,
    frames: Vec<Frame>,
    /// i32 bits made from a float by bits_of: that float (it dominates every use of the bits).
    bits_to_f: HashMap<Value, Value>,
    /// Float views made in the current block.
    local_f: HashMap<Value, Value>,
    cb_arg: BTreeMap<u32, u32>,
    uav_arg: BTreeMap<u32, u32>,
    sizes_arg: Option<u32>,
    /// Raw/structured SRV t# -> (device buffer argument, index in the sizes array).
    srv_arg: BTreeMap<u32, (u32, u32)>,
    /// SRV t# textures and typed UAV u# textures.
    tex: BTreeMap<u32, Tex>,
    utex: BTreeMap<u32, Tex>,
    /// s# -> sampler argument.
    samp: BTreeMap<u32, u32>,
    /// u# -> kernel argument of its append/consume counter.
    counter_arg: BTreeMap<u32, u32>,
    builtin_arg: u32,
    /// AIR 2.8+ texture reads take air.get_read_sampler() and a texel offset; AIR 2.6 and
    /// 2.7 (our Metal 3.1 and 3.2 targets) take neither.
    read_sampler: bool,
    /// MslOpt::SPECLOAD (as the MSL translation was made): guarded reads load at an
    /// in-bounds index or coordinate and select D3D's zero, with no branch around them.
    spec: bool,
    /// Fast-math flags of float instructions (none under AirTarget::safe_math).
    fm: FastMath,
    /// MslOpt::HWLD (as the MSL translation was made): texture ld reads unguarded.
    hw: bool,
    tgsm: BTreeMap<u32, (Value, u32, u32)>,
    /// The immediate constant buffer global and its rows.
    icb: Option<(Value, u32)>,
    /// x# -> (its private array, rows).
    xregs: BTreeMap<u32, (Value, u32)>,
    /// The expected-value slot of compare-exchange.
    scratch: Option<Value>,
    i32t: TypeId,
    i64t: TypeId,
    f32t: TypeId,
}

fn swizzle(o: &Operand, l: [Value; 4]) -> [Value; 4] {
    match o.select {
        Select::Swizzle(s) => s.map(|c| l[usize::from(c & 3)]),
        Select::Select1(c) => [l[usize::from(c & 3)]; 4],
        _ => l,
    }
}

fn dst_mask(o: &Operand) -> u8 {
    match o.select {
        Select::Mask(m) => m,
        _ => 1,
    }
}

fn operand(i: &Instruction, k: usize) -> R<&Operand> {
    i.operands
        .get(k)
        .ok_or_else(|| Fallback::Refused(format!("{}: operand {k} missing", i.op.name)))
}

impl Tx<'_> {
    fn c32(&mut self, v: u32) -> Value {
        self.b.m.const_u32(v)
    }

    fn goto(&mut self, blk: BlockId) {
        self.b.position_at_end(blk);
        self.local_f.clear();
    }

    fn new_block(&mut self) -> BlockId {
        self.b.add_block("")
    }

    fn cur(&self) -> BlockId {
        self.b.current_block().unwrap_or(BlockId(0))
    }

    /// Leave the current block dead: later instructions land in a block nothing reaches.
    fn go_dead(&mut self) {
        let blk = self.new_block();
        self.goto(blk);
        self.live = false;
    }

    fn f_of(&mut self, bits: Value) -> Value {
        if let Some(&f) = self
            .bits_to_f
            .get(&bits)
            .or_else(|| self.local_f.get(&bits))
        {
            return f;
        }
        let f = self.b.cast(CastOp::BitCast, bits, self.f32t);
        self.local_f.insert(bits, f);
        f
    }

    fn bits_of(&mut self, f: Value) -> Value {
        let v = self.b.cast(CastOp::BitCast, f, self.i32t);
        self.bits_to_f.insert(v, f);
        v
    }

    fn intrin(&mut self, name: &str, ret: TypeId, args: &[Value], pure: bool) -> Value {
        let params: Vec<TypeId> = args.iter().map(|a| self.b.ty_of(*a)).collect();
        let fty = self.b.m.function_type(ret, params, false);
        let attrs = if pure {
            AttrList::func(&[EnumAttr::NoUnwind, EnumAttr::ReadNone, EnumAttr::WillReturn])
        } else {
            AttrList::func(&[EnumAttr::NoUnwind, EnumAttr::WillReturn])
        };
        let f = self.b.m.declare(name, fty, attrs);
        self.b.call(f, args, AttrList::default(), FastMath::NONE)
    }

    fn ff(&mut self, name: &str, args: &[Value]) -> Value {
        let t = self.f32t;
        self.intrin(name, t, args, true)
    }

    fn builtin3(&mut self, k: u32) -> [Value; 4] {
        let v = self.b.arg(self.builtin_arg + k);
        let mut out = [self.c32(0); 4];
        for (c, o) in out.iter_mut().take(3).enumerate() {
            let ix = self.c32(c as u32);
            *o = self.b.extract_element(v, ix);
        }
        out
    }

    fn idx64(&mut self, v: Value) -> Value {
        let t = self.i64t;
        self.b.cast(CastOp::ZExt, v, t)
    }

    /// Register components (raw i32 bits) before swizzle and modifiers.
    fn lanes(&mut self, o: &Operand) -> R<[Value; 4]> {
        Ok(match o.ty {
            reg::TEMP => {
                let r = imm_index(o, 0)? as usize;
                let Some(s) = self.regs.get(r * 4..r * 4 + 4) else {
                    return Err(Fallback::Refused(format!("r{r} not declared")));
                };
                [s[0], s[1], s[2], s[3]]
            }
            reg::IMMEDIATE32 => match o.imm.as_slice() {
                [v] => [self.c32(*v); 4],
                [a, b, c, d] => [self.c32(*a), self.c32(*b), self.c32(*c), self.c32(*d)],
                _ => return Err(Fallback::Refused("immediate of odd size".into())),
            },
            reg::CONSTANT_BUFFER => self.cb_row(o)?,
            reg::IMMEDIATE_CONSTANT_BUFFER => {
                let (Some((g, rows)), Some(ix)) = (self.icb, o.indices.first()) else {
                    return Err(Fallback::Refused("icb not declared".into()));
                };
                self.indexed_row(rows, ix, false, |t, i| {
                    let z = t.b.m.const_i64(0);
                    t.b.gep(true, g, &[z, i])
                })?
            }
            reg::INPUT_THREAD_ID => self.builtin3(0),
            reg::INPUT_THREAD_GROUP_ID => self.builtin3(1),
            reg::INPUT_THREAD_ID_IN_GROUP => self.builtin3(2),
            reg::INPUT_THREAD_ID_IN_GROUP_FLATTENED => [self.b.arg(self.builtin_arg + 3); 4],
            reg::INDEXABLE_TEMP => self.x_lanes(o)?,
            _ => return unsupported("source register type"),
        })
    }

    fn cb_row(&mut self, o: &Operand) -> R<[Value; 4]> {
        let slot = imm_index(o, 0)?;
        let (Some(&arg), Some(&rows)) = (self.cb_arg.get(&slot), self.d.cbs.get(&slot)) else {
            return Err(Fallback::Refused(format!("cb{slot} not declared")));
        };
        let Some(ix) = o.indices.get(1) else {
            return Err(Fallback::Refused("cb without a row".into()));
        };
        let ptr = self.b.arg(arg);
        self.indexed_row(rows, ix, true, |t, i| t.b.gep(true, ptr, &[i]))
    }

    /// Row ix (immediate plus optional register) of a table of rows uint4 rows, as the MSL
    /// path's bounded(): a register index past the end reads 0 when zero_oob (constant buffers)
    /// and the last row otherwise (the icb); an immediate past the end of the icb is refused.
    fn indexed_row(
        &mut self,
        rows: u32,
        ix: &Index,
        zero_oob: bool,
        row_ptr: impl FnOnce(&mut Self, Value) -> Value,
    ) -> R<[Value; 4]> {
        let zero = self.c32(0);
        let row = match &ix.rel {
            None => {
                if ix.imm >= u64::from(rows) {
                    if !zero_oob {
                        return Err(Fallback::Refused(format!("icb[{}] out of range", ix.imm)));
                    }
                    return Ok([zero; 4]);
                }
                self.c32(ix.imm as u32)
            }
            Some(rel) => {
                let r = self.src_i(rel)?[0];
                let base = self.c32(ix.imm.min(u64::from(u32::MAX)) as u32);
                self.b.add(r, base)
            }
        };
        let last = self.c32(rows.saturating_sub(1));
        let n = self.c32(rows);
        let inb = self.b.icmp(IntPred::Ult, row, n);
        let clamped = self.b.select(inb, row, last);
        let ix64 = self.idx64(clamped);
        let p = row_ptr(self, ix64);
        let v = self.b.load(p, 16, false);
        let mut out = [zero; 4];
        for (c, o) in out.iter_mut().enumerate() {
            let k = self.c32(c as u32);
            let e = self.b.extract_element(v, k);
            *o = if zero_oob && ix.rel.is_some() {
                self.b.select(inb, e, zero)
            } else {
                e
            };
        }
        Ok(out)
    }

    fn src_i(&mut self, o: &Operand) -> R<[Value; 4]> {
        let l = self.lanes(o)?;
        let mut l = swizzle(o, l);
        if o.modifier & 1 != 0 {
            let zero = self.c32(0);
            for v in &mut l {
                *v = self.b.sub(zero, *v);
            }
        }
        Ok(l)
    }

    fn src_f(&mut self, o: &Operand) -> R<[Value; 4]> {
        let mut l = if o.ty == reg::IMMEDIATE32 {
            let words: [u32; 4] = match o.imm.as_slice() {
                [v] => [*v; 4],
                [a, b, c, d] => [*a, *b, *c, *d],
                _ => return Err(Fallback::Refused("immediate of odd size".into())),
            };
            words.map(|w| self.b.m.const_f32(f32::from_bits(w)))
        } else {
            let raw = self.lanes(o)?;
            swizzle(o, raw).map(|v| self.f_of(v))
        };
        if o.modifier & 2 != 0 {
            for v in &mut l {
                *v = self.ff("air.fast_fabs.f32", &[*v]);
            }
        }
        if o.modifier & 1 != 0 {
            for v in &mut l {
                *v = self.b.fneg(*v, self.fm);
            }
        }
        Ok(l)
    }

    /// Source as raw bits, with float modifiers applied when present (mov, movc, stores).
    fn src_bits(&mut self, o: &Operand) -> R<[Value; 4]> {
        if o.modifier == 0 {
            let l = self.lanes(o)?;
            return Ok(swizzle(o, l));
        }
        let f = self.src_f(o)?;
        Ok(f.map(|v| self.bits_of(v)))
    }

    fn write(&mut self, o: &Operand, c: usize, bits: Value) -> R<()> {
        match o.ty {
            reg::TEMP => {
                let r = imm_index(o, 0)? as usize;
                let Some(slot) = self.regs.get_mut(r * 4 + c) else {
                    return Err(Fallback::Refused(format!("r{r} not declared")));
                };
                *slot = bits;
                Ok(())
            }
            reg::NULL => Ok(()),
            reg::INDEXABLE_TEMP => self.x_write(o, c, bits),
            _ => unsupported("destination register type"),
        }
    }

    fn write_f(&mut self, o: &Operand, c: usize, f: Value, sat: bool) -> R<()> {
        let f = if sat {
            self.ff("air.fast_saturate.f32", &[f])
        } else {
            f
        };
        let bits = self.bits_of(f);
        self.write(o, c, bits)
    }

    /// dst = op(srcs...) per masked component, float domain.
    fn map_f(
        &mut self,
        i: &Instruction,
        n: usize,
        op: impl Fn(&mut Self, &[Value]) -> Value,
    ) -> R<()> {
        let mut srcs = Vec::with_capacity(n);
        for k in 1..=n {
            srcs.push(self.src_f(operand(i, k)?)?);
        }
        let dst = operand(i, 0)?;
        for c in 0..4 {
            if dst_mask(dst) & (1 << c) != 0 {
                let a: Vec<Value> = srcs.iter().map(|s| s[c]).collect();
                let v = op(self, &a);
                self.write_f(dst, c, v, i.saturate)?;
            }
        }
        Ok(())
    }

    /// dst = op(srcs...) per masked component, integer domain.
    fn map_i(
        &mut self,
        i: &Instruction,
        dst_k: usize,
        srcs_from: usize,
        n: usize,
        op: impl Fn(&mut Self, &[Value]) -> Value,
    ) -> R<()> {
        let mut srcs = Vec::with_capacity(n);
        for k in srcs_from..srcs_from + n {
            srcs.push(self.src_i(operand(i, k)?)?);
        }
        let dst = operand(i, dst_k)?;
        for c in 0..4 {
            if dst_mask(dst) & (1 << c) != 0 {
                let a: Vec<Value> = srcs.iter().map(|s| s[c]).collect();
                let v = op(self, &a);
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    fn cmp_f(&mut self, i: &Instruction, p: FloatPred) -> R<()> {
        let (x, y) = (operand(i, 1)?, operand(i, 2)?);
        if x == y && x.ty != reg::IMMEDIATE32 && matches!(p, FloatPred::Oeq | FloatPred::Une) {
            let l = self.lanes(x)?;
            let l = swizzle(x, l);
            let (abs, inf) = (self.c32(0x7fff_ffff), self.c32(0x7f80_0000));
            let pred = if p == FloatPred::Une {
                IntPred::Ugt
            } else {
                IntPred::Ule
            };
            let dst = operand(i, 0)?;
            for (c, &w) in l.iter().enumerate() {
                if dst_mask(dst) & (1 << c) != 0 {
                    let m = self.b.and(w, abs);
                    let v = self.icmp_mask(pred, m, inf);
                    self.write(dst, c, v)?;
                }
            }
            return Ok(());
        }
        let a = self.src_f(operand(i, 1)?)?;
        let b = self.src_f(operand(i, 2)?)?;
        let dst = operand(i, 0)?;
        for c in 0..4 {
            if dst_mask(dst) & (1 << c) != 0 {
                let t = self.b.fcmp(p, a[c], b[c], self.fm);
                let v = self.mask_of(t);
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    fn mask_of(&mut self, t: Value) -> Value {
        let (ones, zero) = (self.c32(u32::MAX), self.c32(0));
        self.b.select(t, ones, zero)
    }

    fn icmp_mask(&mut self, p: IntPred, a: Value, b: Value) -> Value {
        let t = self.b.icmp(p, a, b);
        self.mask_of(t)
    }

    fn pick(&mut self, p: IntPred, a: Value, b: Value) -> Value {
        let t = self.b.icmp(p, a, b);
        self.b.select(t, a, b)
    }

    fn shift(&mut self, op: BinOp, a: Value, s: Value) -> Value {
        let m = self.c32(31);
        let s = self.b.and(s, m);
        self.b.bin(op, a, s, 0)
    }

    fn dot(&mut self, i: &Instruction, n: usize) -> R<()> {
        let a = self.src_f(operand(i, 1)?)?;
        let b = self.src_f(operand(i, 2)?)?;
        let va = self.vec_of(&a[..n]);
        let vb = self.vec_of(&b[..n]);
        let acc = self.ff(&format!("air.dot.v{n}f32"), &[va, vb]);
        let dst = operand(i, 0)?;
        for c in 0..4 {
            if dst_mask(dst) & (1 << c) != 0 {
                self.write_f(dst, c, acc, i.saturate)?;
            }
        }
        Ok(())
    }

    /// The test of if, breakc, continuec and retc: bit 18 of the opcode token = nonzero.
    fn test(&mut self, i: &Instruction) -> R<Value> {
        let v = self.src_i(operand(i, 0)?)?[0];
        let zero = self.c32(0);
        let p = if i.controls & (1 << 7) != 0 {
            IntPred::Ne
        } else {
            IntPred::Eq
        };
        Ok(self.b.icmp(p, v, zero))
    }

    fn merge(&mut self, ends: &[(BlockId, Vec<Value>)]) {
        let Some((_, first)) = ends.first() else {
            return;
        };
        if ends.len() == 1 {
            self.regs = first.clone();
            return;
        }
        let i32t = self.i32t;
        let mut out = first.clone();
        for (k, slot) in out.iter_mut().enumerate() {
            if ends.iter().all(|(_, s)| s[k] == first[k]) {
                continue;
            }
            let phi = self.b.phi(i32t);
            for (blk, s) in ends {
                self.b.add_incoming(phi, s[k], *blk);
            }
            *slot = phi;
        }
        self.regs = out;
    }

    fn innermost_loop(&mut self) -> R<&mut Frame> {
        self.frames
            .iter_mut()
            .rev()
            .find(|f| matches!(f, Frame::Loop { .. }))
            .ok_or_else(|| Fallback::Refused("break or continue outside a loop".into()))
    }

    fn add_back_edge(&mut self) -> R<BlockId> {
        let cur = self.cur();
        let (header, phis) = match self.innermost_loop()? {
            Frame::Loop { header, phis, .. } => (*header, phis.clone()),
            _ => return Err(Fallback::Internal("loop frame".into())),
        };
        if let Some(phis) = phis {
            let regs = self.regs.clone();
            for (p, v) in phis.iter().zip(&regs) {
                self.b.add_incoming(*p, *v, cur);
            }
        }
        Ok(header)
    }

    /// The innermost loop or switch: what break leaves.
    fn innermost_breakable(&mut self) -> R<&mut Frame> {
        self.frames
            .iter_mut()
            .rev()
            .find(|f| matches!(f, Frame::Loop { .. } | Frame::Switch(_)))
            .ok_or_else(|| Fallback::Refused("break outside a loop or switch".into()))
    }

    fn add_break(&mut self) -> R<BlockId> {
        let cur = self.cur();
        let regs = self.regs.clone();
        match self.innermost_breakable()? {
            Frame::Loop { exit, breaks, .. } => {
                breaks.push((cur, regs));
                Ok(*exit)
            }
            Frame::Switch(s) => {
                s.breaks.push((cur, regs));
                Ok(s.exit)
            }
            Frame::If { .. } => Err(Fallback::Internal("loop frame".into())),
        }
    }

    fn ins(&mut self, i: &Instruction) -> R<()> {
        use BinOp::*;
        let fm = self.fm;
        match i.op.name {
            n if n.starts_with("dcl_") => {}
            "nop" | "customdata" => {}
            // ---- control flow ----
            "if" => {
                let c = self.test(i)?;
                let (then, else_block, merge) =
                    (self.new_block(), self.new_block(), self.new_block());
                self.b.cond_br(c, then, else_block);
                self.frames.push(Frame::If {
                    else_block,
                    merge,
                    snapshot: self.regs.clone(),
                    entry_live: self.live,
                    then_end: None,
                    in_else: false,
                });
                self.goto(then);
            }
            "else" => {
                let (cur, live, regs) = (self.cur(), self.live, self.regs.clone());
                let Some(Frame::If {
                    else_block,
                    merge,
                    snapshot,
                    entry_live,
                    then_end,
                    in_else,
                }) = self.frames.last_mut()
                else {
                    return Err(Fallback::Refused("else without if".into()));
                };
                if *in_else {
                    return Err(Fallback::Refused("two elses".into()));
                }
                *in_else = true;
                if live {
                    *then_end = Some((cur, regs));
                }
                let (else_block, merge, entry_live) = (*else_block, *merge, *entry_live);
                let snap = snapshot.clone();
                if live {
                    self.b.br(merge);
                } else {
                    self.b.unreachable();
                }
                self.goto(else_block);
                self.regs = snap;
                self.live = entry_live;
            }
            "endif" => {
                let (cur, live, regs) = (self.cur(), self.live, self.regs.clone());
                let Some(Frame::If {
                    else_block,
                    merge,
                    snapshot,
                    entry_live,
                    then_end,
                    in_else,
                }) = self.frames.pop()
                else {
                    return Err(Fallback::Refused("endif without if".into()));
                };
                let mut ends = Vec::new();
                if live {
                    self.b.br(merge);
                    ends.push((cur, regs));
                } else {
                    self.b.unreachable();
                }
                ends.extend(then_end);
                if !in_else {
                    self.goto(else_block);
                    self.b.br(merge);
                    if entry_live {
                        ends.push((else_block, snapshot.clone()));
                    }
                }
                self.goto(merge);
                if ends.is_empty() {
                    self.regs = snapshot;
                    self.live = false;
                } else {
                    self.merge(&ends);
                    self.live = true;
                }
            }
            "loop" => {
                let (pre, header, exit) = (self.cur(), self.new_block(), self.new_block());
                self.b.br(header);
                self.goto(header);
                let phis = if self.live {
                    let i32t = self.i32t;
                    let regs = self.regs.clone();
                    let mut phis = Vec::with_capacity(regs.len());
                    for v in regs {
                        let p = self.b.phi(i32t);
                        self.b.add_incoming(p, v, pre);
                        phis.push(p);
                    }
                    self.regs = phis.clone();
                    Some(phis)
                } else {
                    None
                };
                self.frames.push(Frame::Loop {
                    header,
                    exit,
                    phis,
                    breaks: Vec::new(),
                });
            }
            "endloop" => {
                if self.live {
                    let header = self.add_back_edge()?;
                    self.b.br(header);
                } else {
                    self.b.unreachable();
                }
                let Some(Frame::Loop { exit, breaks, .. }) = self.frames.pop() else {
                    return Err(Fallback::Refused("endloop without loop".into()));
                };
                self.goto(exit);
                if breaks.is_empty() {
                    self.live = false;
                } else {
                    self.merge(&breaks);
                    self.live = true;
                }
            }
            "break" | "continue" => {
                if self.live {
                    let to = if i.op.name == "break" {
                        self.add_break()?
                    } else {
                        self.add_back_edge()?
                    };
                    self.b.br(to);
                    self.go_dead();
                } else if i.op.name == "break" {
                    self.innermost_breakable()?;
                } else {
                    self.innermost_loop()?;
                }
            }
            "breakc" | "continuec" => {
                if self.live {
                    let c = self.test(i)?;
                    let to = if i.op.name == "breakc" {
                        self.add_break()?
                    } else {
                        self.add_back_edge()?
                    };
                    let cont = self.new_block();
                    self.b.cond_br(c, to, cont);
                    self.goto(cont);
                } else if i.op.name == "breakc" {
                    self.innermost_breakable()?;
                } else {
                    self.innermost_loop()?;
                }
            }
            "ret" => {
                if self.live && !self.frames.is_empty() {
                    self.b.ret(None);
                    self.go_dead();
                }
            }
            "switch" => self.switch_begin(i)?,
            "case" | "default" => self.switch_label(i)?,
            "endswitch" => self.switch_end()?,
            "retc" => {
                if self.live {
                    let c = self.test(i)?;
                    let (r, cont) = (self.new_block(), self.new_block());
                    self.b.cond_br(c, r, cont);
                    self.goto(r);
                    self.b.ret(None);
                    self.goto(cont);
                }
            }
            // ---- moves ----
            "mov" => {
                let s = self.src_bits(operand(i, 1)?)?;
                let dst = operand(i, 0)?;
                for (c, &v) in s.iter().enumerate() {
                    if dst_mask(dst) & (1 << c) != 0 {
                        if i.saturate {
                            let f = self.f_of(v);
                            self.write_f(dst, c, f, true)?;
                        } else {
                            self.write(dst, c, v)?;
                        }
                    }
                }
            }
            "movc" => {
                let cond = self.src_i(operand(i, 1)?)?;
                let a = self.src_bits(operand(i, 2)?)?;
                let b = self.src_bits(operand(i, 3)?)?;
                let dst = operand(i, 0)?;
                let zero = self.c32(0);
                for c in 0..4 {
                    if dst_mask(dst) & (1 << c) != 0 {
                        let t = self.b.icmp(IntPred::Ne, cond[c], zero);
                        let v = self.b.select(t, a[c], b[c]);
                        if i.saturate {
                            let f = self.f_of(v);
                            self.write_f(dst, c, f, true)?;
                        } else {
                            self.write(dst, c, v)?;
                        }
                    }
                }
            }
            // ---- float ----
            "add" => self.map_f(i, 2, |t, a| t.b.fbin(FAdd, a[0], a[1], fm))?,
            "mul" => self.map_f(i, 2, |t, a| t.b.fbin(FMul, a[0], a[1], fm))?,
            "div" => self.map_f(i, 2, |t, a| t.b.fbin(FDiv, a[0], a[1], fm))?,
            "mad" => self.map_f(i, 3, |t, a| t.ff("air.fma.f32", a))?,
            "min" => self.map_f(i, 2, |t, a| t.ff("air.fast_fmin.f32", a))?,
            "max" => self.map_f(i, 2, |t, a| t.ff("air.fast_fmax.f32", a))?,
            "sqrt" => self.map_f(i, 1, |t, a| t.ff("air.fast_sqrt.f32", a))?,
            "rsq" => self.map_f(i, 1, |t, a| t.ff("air.fast_rsqrt.f32", a))?,
            "rcp" => self.map_f(i, 1, |t, a| {
                let one = t.b.m.const_f32(1.0);
                t.b.fbin(FDiv, one, a[0], fm)
            })?,
            "exp" => self.map_f(i, 1, |t, a| t.ff("air.fast_exp2.f32", a))?,
            "log" => self.map_f(i, 1, |t, a| t.ff("air.fast_log2.f32", a))?,
            "frc" => self.map_f(i, 1, |t, a| t.ff("air.fast_fract.f32", a))?,
            "round_ne" => self.map_f(i, 1, |t, a| t.ff("air.fast_rint.f32", a))?,
            "round_ni" => self.map_f(i, 1, |t, a| t.ff("air.fast_floor.f32", a))?,
            "round_pi" => self.map_f(i, 1, |t, a| t.ff("air.fast_ceil.f32", a))?,
            "round_z" => self.map_f(i, 1, |t, a| t.ff("air.fast_trunc.f32", a))?,
            "dp2" => self.dot(i, 2)?,
            "dp3" => self.dot(i, 3)?,
            "dp4" => self.dot(i, 4)?,
            "eq" => self.cmp_f(i, FloatPred::Oeq)?,
            "ne" => self.cmp_f(i, FloatPred::Une)?,
            "lt" => self.cmp_f(i, FloatPred::Olt)?,
            "ge" => self.cmp_f(i, FloatPred::Oge)?,
            "ftoi" | "ftou" => {
                let name = if i.op.name == "ftoi" {
                    "air.convert.s.i32.f.f32"
                } else {
                    "air.convert.u.i32.f.f32"
                };
                let s = self.src_f(operand(i, 1)?)?;
                let dst = operand(i, 0)?;
                let i32t = self.i32t;
                for (c, &x) in s.iter().enumerate() {
                    if dst_mask(dst) & (1 << c) != 0 {
                        let v = self.intrin(name, i32t, &[x], true);
                        self.write(dst, c, v)?;
                    }
                }
            }
            "itof" | "utof" => {
                let name = if i.op.name == "itof" {
                    "air.convert.f.f32.s.i32"
                } else {
                    "air.convert.f.f32.u.i32"
                };
                let s = self.src_i(operand(i, 1)?)?;
                let dst = operand(i, 0)?;
                for (c, &x) in s.iter().enumerate() {
                    if dst_mask(dst) & (1 << c) != 0 {
                        let v = self.ff(name, &[x]);
                        self.write_f(dst, c, v, i.saturate)?;
                    }
                }
            }
            // ---- integer ----
            "iadd" => self.map_i(i, 0, 1, 2, |t, a| t.b.add(a[0], a[1]))?,
            "imad" | "umad" => self.map_i(i, 0, 1, 3, |t, a| {
                let p = t.b.mul(a[0], a[1]);
                t.b.add(p, a[2])
            })?,
            "ineg" => self.map_i(i, 0, 1, 1, |t, a| {
                let z = t.c32(0);
                t.b.sub(z, a[0])
            })?,
            "not" => self.map_i(i, 0, 1, 1, |t, a| {
                let m = t.c32(u32::MAX);
                t.b.xor(a[0], m)
            })?,
            "and" => self.map_i(i, 0, 1, 2, |t, a| t.b.and(a[0], a[1]))?,
            "or" => self.map_i(i, 0, 1, 2, |t, a| t.b.or(a[0], a[1]))?,
            "xor" => self.map_i(i, 0, 1, 2, |t, a| t.b.xor(a[0], a[1]))?,
            "ishl" => self.map_i(i, 0, 1, 2, |t, a| t.shift(Shl, a[0], a[1]))?,
            "ishr" => self.map_i(i, 0, 1, 2, |t, a| t.shift(AShr, a[0], a[1]))?,
            "ushr" => self.map_i(i, 0, 1, 2, |t, a| t.shift(LShr, a[0], a[1]))?,
            "imax" => self.map_i(i, 0, 1, 2, |t, a| t.pick(IntPred::Sgt, a[0], a[1]))?,
            "imin" => self.map_i(i, 0, 1, 2, |t, a| t.pick(IntPred::Slt, a[0], a[1]))?,
            "umax" => self.map_i(i, 0, 1, 2, |t, a| t.pick(IntPred::Ugt, a[0], a[1]))?,
            "umin" => self.map_i(i, 0, 1, 2, |t, a| t.pick(IntPred::Ult, a[0], a[1]))?,
            "ieq" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Eq, a[0], a[1]))?,
            "ine" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Ne, a[0], a[1]))?,
            "ilt" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Slt, a[0], a[1]))?,
            "ige" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Sge, a[0], a[1]))?,
            "ult" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Ult, a[0], a[1]))?,
            "uge" => self.map_i(i, 0, 1, 2, |t, a| t.icmp_mask(IntPred::Uge, a[0], a[1]))?,
            "imul" | "umul" => {
                let ext = if i.op.name == "imul" {
                    CastOp::SExt
                } else {
                    CastOp::ZExt
                };
                let (i64t, i32t) = (self.i64t, self.i32t);
                self.map_i(i, 0, 2, 2, |t, a| {
                    let (x, y) = (t.b.cast(ext, a[0], i64t), t.b.cast(ext, a[1], i64t));
                    let p = t.b.mul(x, y);
                    let s = t.b.m.const_i64(32);
                    let h = t.b.bin(LShr, p, s, 0);
                    t.b.cast(CastOp::Trunc, h, i32t)
                })?;
                self.map_i(i, 1, 2, 2, |t, a| t.b.mul(a[0], a[1]))?;
            }
            "udiv" => {
                let a = self.src_i(operand(i, 2)?)?;
                let d = self.src_i(operand(i, 3)?)?;
                for (dk, op) in [(0, UDiv), (1, URem)] {
                    let dst = operand(i, dk)?;
                    for c in 0..4 {
                        if dst_mask(dst) & (1 << c) != 0 {
                            let (zero, one, ones) = (self.c32(0), self.c32(1), self.c32(u32::MAX));
                            let z = self.b.icmp(IntPred::Eq, d[c], zero);
                            let dd = self.b.select(z, one, d[c]);
                            let q = self.b.bin(op, a[c], dd, 0);
                            let v = self.b.select(z, ones, q);
                            self.write(dst, c, v)?;
                        }
                    }
                }
            }
            "countbits" => self.map_i(i, 0, 1, 1, |t, a| t.u32_intrin("air.popcount.i32", a))?,
            "bfrev" => self.map_i(i, 0, 1, 1, |t, a| t.u32_intrin("air.reverse_bits.i32", a))?,
            "firstbit_hi" | "firstbit_lo" | "firstbit_shi" => self.firstbit(i)?,
            "ubfe" | "ibfe" => self.bfe(i)?,
            "bfi" => self.bfi(i)?,
            "f32tof16" => self.f32tof16(i)?,
            "f16tof32" => self.f16tof32(i)?,
            "sincos" => self.sincos(i)?,
            "swapc" => self.swapc(i)?,
            // ---- memory ----
            "ld_raw" | "ld_structured" => self.load_mem(i)?,
            // ---- textures ----
            "sample" | "sample_b" | "sample_d" | "sample_c" | "sample_l" | "sample_c_lz" => {
                self.sample(i)?
            }
            "gather4" | "gather4_c" | "gather4_po" | "gather4_po_c" => self.gather(i)?,
            "ld" | "ld_ms" => self.load(i)?,
            "ld_uav_typed" | "store_uav_typed" => self.uav_typed(i)?,
            "resinfo" => self.resinfo(i)?,
            "store_raw" | "store_structured" => self.store_mem(i)?,
            "atomic_iadd" | "atomic_and" | "atomic_or" | "atomic_xor" | "atomic_imax"
            | "atomic_imin" | "atomic_umax" | "atomic_umin" => self.atomic(i, false)?,
            "imm_atomic_iadd" | "imm_atomic_and" | "imm_atomic_or" | "imm_atomic_xor"
            | "imm_atomic_imax" | "imm_atomic_imin" | "imm_atomic_umax" | "imm_atomic_umin"
            | "imm_atomic_exch" => self.atomic(i, true)?,
            "imm_atomic_cmp_exch" | "atomic_cmp_store" => self.cmp_exch(i)?,
            "imm_atomic_alloc" | "imm_atomic_consume" => self.counter(i)?,
            "sync" => {
                let f = i.controls & 0xf;
                if f & 1 == 0 {
                    self.fence(f);
                    return Ok(());
                }
                let mut flags = air::MEM_NONE;
                if f & 2 != 0 {
                    flags |= air::MEM_THREADGROUP;
                }
                if f & 0xc != 0 {
                    flags |= air::MEM_DEVICE;
                    if !self.utex.is_empty() {
                        flags |= air::MEM_TEXTURE;
                    }
                }
                air::wg_barrier(&mut self.b, flags);
            }
            other => return unsupported(other),
        }
        Ok(())
    }

    fn mem(&self, o: &Operand) -> R<(Mem, u32)> {
        let n = imm_index(o, 0)?;
        match o.ty {
            reg::UNORDERED_ACCESS_VIEW => match self.d.uavs.get(&n) {
                Some(&stride) => Ok((Mem::Uav(n), stride)),
                None => Err(Fallback::Refused(format!("u{n} not declared"))),
            },
            reg::THREAD_GROUP_SHARED_MEMORY => match self.tgsm.get(&n) {
                Some(&(_, _, stride)) => Ok((Mem::Tgsm(n), stride)),
                None => Err(Fallback::Refused(format!("g{n} not declared"))),
            },
            reg::RESOURCE => match (self.srv_arg.contains_key(&n), self.d.srvs.get(&n)) {
                (true, Some(&stride)) => Ok((Mem::Srv(n), stride)),
                (false, Some(&stride)) if self.tex.get(&n).is_some_and(|t| t.is_buffer()) => {
                    Ok((Mem::SrvTex(n), stride))
                }
                (false, Some(_)) => unsupported("texture-buffer SRVs"),
                _ => Err(Fallback::Refused(format!("raw access to typed t{n}"))),
            },
            _ => unsupported("memory register type"),
        }
    }

    /// Byte address of a raw (byte offset in x) or structured (index, then offset) access.
    /// The address operands of a raw (byte address) or structured (index, byte offset) access
    /// at operand first; the offset is 0 for raw accesses.
    fn addr_of(&mut self, i: &Instruction, first: usize, structured: bool) -> R<(Value, Value)> {
        let a = self.src_i(operand(i, first)?)?[0];
        let off = if structured {
            self.src_i(operand(i, first + 1)?)?[0]
        } else {
            self.c32(0)
        };
        Ok((a, off))
    }

    /// The memory's size in 32-bit words.
    fn words(&mut self, mem: Mem) -> R<Value> {
        Ok(match mem {
            Mem::Uav(n) => {
                let Some(arg) = self.sizes_arg else {
                    return Err(Fallback::Internal("no UAV sizes".into()));
                };
                let base = self.b.arg(arg);
                let k = self.c32(n);
                let k = self.idx64(k);
                let p = self.b.gep(true, base, &[k]);
                let bytes = self.b.load(p, 4, false);
                let two = self.c32(2);
                self.b.bin(BinOp::LShr, bytes, two, 0)
            }
            Mem::Tgsm(n) => {
                let words = self.tgsm.get(&n).map_or(0, |t| t.1);
                self.c32(words)
            }
            Mem::SrvTex(n) => self.srv_tb_width(n)?,
            Mem::Srv(n) => {
                let (Some(arg), Some(&(_, slot))) = (self.sizes_arg, self.srv_arg.get(&n)) else {
                    return Err(Fallback::Internal("no SRV size".into()));
                };
                let base = self.b.arg(arg);
                let k = self.c32(slot);
                let k = self.idx64(k);
                let p = self.b.gep(true, base, &[k]);
                let bytes = self.b.load(p, 4, false);
                let two = self.c32(2);
                self.b.bin(BinOp::LShr, bytes, two, 0)
            }
        })
    }

    fn word_ptr(&mut self, mem: Mem, w: Value) -> R<Value> {
        let w64 = self.idx64(w);
        Ok(match mem {
            Mem::Uav(n) => {
                let Some(&arg) = self.uav_arg.get(&n) else {
                    return Err(Fallback::Internal("uav arg".into()));
                };
                let base = self.b.arg(arg);
                self.b.gep(true, base, &[w64])
            }
            Mem::Tgsm(n) => {
                let Some(&(g, _, _)) = self.tgsm.get(&n) else {
                    return Err(Fallback::Internal("tgsm".into()));
                };
                let z = self.b.m.const_i64(0);
                self.b.gep(true, g, &[z, w64])
            }
            Mem::Srv(n) => {
                let Some(&(arg, _)) = self.srv_arg.get(&n) else {
                    return Err(Fallback::Internal("srv arg".into()));
                };
                let base = self.b.arg(arg);
                self.b.gep(true, base, &[w64])
            }
            Mem::SrvTex(_) => return Err(Fallback::Internal("texture-buffer SRV pointer".into())),
        })
    }

    /// if cond { body }, its value merged with 0 when cond is false.
    fn guarded(
        &mut self,
        cond: Value,
        body: impl FnOnce(&mut Self) -> R<Option<Value>>,
    ) -> R<Option<Value>> {
        let from = self.cur();
        let (then, join) = (self.new_block(), self.new_block());
        self.b.cond_br(cond, then, join);
        self.goto(then);
        let v = body(self)?;
        let then_end = self.cur();
        self.b.br(join);
        self.goto(join);
        Ok(match v {
            Some(v) => {
                let i32t = self.i32t;
                let zero = self.c32(0);
                let phi = self.b.phi(i32t);
                self.b.add_incoming(phi, v, then_end);
                self.b.add_incoming(phi, zero, from);
                Some(phi)
            }
            None => None,
        })
    }

    fn load_mem(&mut self, i: &Instruction) -> R<()> {
        let structured = i.op.name == "ld_structured";
        let src = operand(i, if structured { 3 } else { 2 })?;
        let (mem, stride) = self.mem(src)?;
        let (a, off) = self.addr_of(i, 1, structured)?;
        let stride = if structured { stride.max(4) } else { 0 };
        let nw = self.words(mem)?;
        let zero = self.c32(0);
        let mut words = [zero; 4];
        for (k, wk) in words.iter_mut().enumerate() {
            let (w, inb) = self.mem_word(nw, stride, a, off, k as u32);
            *wk = match mem {
                Mem::Tgsm(_) => {
                    let a = self.b.select(inb, w, zero);
                    let p = self.word_ptr(mem, a)?;
                    let v = self.b.load(p, 4, false);
                    self.b.select(inb, v, zero)
                }
                Mem::SrvTex(n) if self.spec => {
                    let a = self.b.select(inb, w, zero);
                    let v = self.srv_tb_word(n, a)?;
                    self.b.select(inb, v, zero)
                }
                Mem::Uav(_) | Mem::Srv(_) if self.spec => {
                    let a = self.b.select(inb, w, zero);
                    let p = self.word_ptr(mem, a)?;
                    let v = self.b.load(p, 4, false);
                    self.b.select(inb, v, zero)
                }
                Mem::SrvTex(n) => self
                    .guarded(inb, |t| t.srv_tb_word(n, w).map(Some))?
                    .unwrap_or(zero),
                Mem::Uav(_) | Mem::Srv(_) => self
                    .guarded(inb, |t| {
                        let p = t.word_ptr(mem, w)?;
                        Ok(Some(t.b.load(p, 4, false)))
                    })?
                    .unwrap_or(zero),
            };
        }
        let words = swizzle(src, words);
        let dst = operand(i, 0)?;
        for (c, &v) in words.iter().enumerate() {
            if dst_mask(dst) & (1 << c) != 0 {
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    fn store_mem(&mut self, i: &Instruction) -> R<()> {
        let structured = i.op.name == "store_structured";
        let dst = operand(i, 0)?;
        let (mem, stride) = self.mem(dst)?;
        if matches!(mem, Mem::Srv(_) | Mem::SrvTex(_)) {
            return Err(Fallback::Refused("store to an SRV".into()));
        }
        let (a, off) = self.addr_of(i, 1, structured)?;
        let stride = if structured { stride.max(4) } else { 0 };
        let val = self.src_bits(operand(i, if structured { 3 } else { 2 })?)?;
        let nw = self.words(mem)?;
        let mut k = 0u32;
        for (c, &v) in val.iter().enumerate() {
            if dst_mask(dst) & (1 << c) == 0 {
                continue;
            }
            let (w, inb) = self.mem_word(nw, stride, a, off, k);
            k += 1;
            self.guarded(inb, |t| {
                let p = t.word_ptr(mem, w)?;
                t.b.store(v, p, 4, false);
                Ok(None)
            })?;
        }
        Ok(())
    }

    fn atomic(&mut self, i: &Instruction, imm: bool) -> R<()> {
        let op = match i.op.name.trim_start_matches("imm_") {
            "atomic_iadd" => AtomicOp::Add,
            "atomic_and" => AtomicOp::And,
            "atomic_or" => AtomicOp::Or,
            "atomic_xor" => AtomicOp::Xor,
            "atomic_imax" => AtomicOp::SMax,
            "atomic_imin" => AtomicOp::SMin,
            "atomic_umax" => AtomicOp::UMax,
            "atomic_umin" => AtomicOp::UMin,
            "atomic_exch" => AtomicOp::Xchg,
            _ => return unsupported(i.op.name),
        };
        let base = usize::from(imm);
        let target = operand(i, base)?;
        let addr = self.src_i(operand(i, base + 1)?)?;
        let val = self.src_i(operand(i, base + 2)?)?[0];
        let old = if self.typed_uav_operand(target) {
            Some(self.typed_atomic(target, op, addr, val)?)
        } else {
            let (mem, stride) = self.mem(target)?;
            if matches!(mem, Mem::Srv(_) | Mem::SrvTex(_)) {
                return Err(Fallback::Refused("atomic on an SRV".into()));
            }
            let nw = self.words(mem)?;
            let (w, inb) = self.mem_word(nw, stride, addr[0], addr[1], 0);
            self.guarded(inb, |t| {
                let p = t.word_ptr(mem, w)?;
                Ok(Some(air::atomic_rmw_i32(&mut t.b, op, p, val)))
            })?
        };
        if imm {
            let dst = operand(i, 0)?;
            let old = old.unwrap_or_else(|| self.c32(0));
            for c in 0..4 {
                if dst_mask(dst) & (1 << c) != 0 {
                    self.write(dst, c, old)?;
                }
            }
        }
        Ok(())
    }
}
