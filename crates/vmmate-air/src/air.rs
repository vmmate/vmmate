//! AIR conventions on top of the IR: the module header (triple, data layout, module flags, AIR
//! and Metal versions), compute kernel signatures with their air.kernel metadata, threadgroup
//! memory, and the intrinsics the golden kernels use (barrier, device and threadgroup atomics).
//!
//! The conventions (metadata shapes, intrinsic names and argument lists, default versions) were
//! taken as facts from DXMT v0.80 (MIT, (c) 2023 Feifan He: src/airconv/airconv_context.cpp,
//! air_signature.cpp, dxbc_converter.cpp, nt/air_builder.cpp), read as a reference, on
//! 18 Nov 2026. They are DXMT's, not yet checked against AIR that Apple's
//! compiler emits from our own MSL: that comparison is the open P1 item (reports/ for SHADER-AIR-C1).

use crate::bitcode::{self, BitcodeOptions};
use crate::ir::{
    Attr, AttrList, AttrSet, EnumAttr, FastMath, FuncId, FunctionBuilder, Global, Linkage, MdId,
    Module, Type, TypeId, Value,
};
use crate::metallib::{self, FunctionEntry, FunctionType, HeaderOptions, Library};

/// AIR's data layout (64-bit pointers, vec3 padded like vec4).
pub const DATALAYOUT: &str = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32";

/// What the module claims to be: triple, AIR version, Metal language version, SDK version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AirTarget {
    pub triple: String,
    pub air_version: (u32, u32, u32),
    pub language_version: (u32, u32, u32),
    pub sdk_version: Option<(u32, u32)>,
    pub header: HeaderOptions,
    /// Safe float math, for MTLMathModeSafe with fast fp32
    /// functions: no fast-math flags on float instructions and air.compile.fast_math_disable,
    /// so NaN and Inf survive (x != x stays a test); the air.fast_* functions stay. Matches the
    /// MSL path's compile options (vmmate-metal math_safe, VMMATE_MATH_SAFE). Off: every float
    /// instruction is "fast" and the module enables fast math.
    pub safe_math: bool,
}

impl AirTarget {
    /// AIR 2.6 / Metal 3.1 on a macOS 14 triple: DXMT v0.80's default, which macOS 14-26 load.
    pub fn metal31() -> Self {
        AirTarget {
            triple: "air64-apple-macosx14.0.0".into(),
            air_version: (2, 6, 0),
            language_version: (3, 1, 0),
            sdk_version: Some((15, 0)),
            header: HeaderOptions::default(),
            safe_math: false,
        }
    }

    /// AIR 2.7 / Metal 3.2 on a macOS 15 triple (DXMT's Metal 3.2 setting).
    pub fn metal32() -> Self {
        AirTarget {
            triple: "air64-apple-macosx15.0.0".into(),
            air_version: (2, 7, 0),
            language_version: (3, 2, 0),
            ..Self::metal31()
        }
    }
}

impl Default for AirTarget {
    fn default() -> Self {
        Self::metal31()
    }
}

/// Module flag behaviours (LLVM's numbering).
pub const FLAG_ERROR: u32 = 1;
pub const FLAG_WARNING: u32 = 2;
pub const FLAG_MAX: u32 = 7;

/// A module with AIR's header: triple, data layout, module flags and version metadata.
pub fn new_module(target: &AirTarget, source_filename: &str) -> Module {
    let mut m = Module::new(source_filename, &target.triple, DATALAYOUT);
    if let Some((maj, min)) = target.sdk_version {
        let i32t = m.i32();
        let arr = m.array(2, i32t);
        let a = m.const_u32(maj);
        let b = m.const_u32(min);
        let v = m.const_aggregate(arr, &[a, b]);
        m.add_module_flag(FLAG_WARNING, "SDK Version", v);
    }
    for (behaviour, key, value) in [
        (FLAG_ERROR, "wchar_size", 4),
        (FLAG_MAX, "frame-pointer", 2),
        (FLAG_MAX, "air.max_device_buffers", 31),
        (FLAG_MAX, "air.max_constant_buffers", 31),
        (FLAG_MAX, "air.max_threadgroup_buffers", 31),
        (FLAG_MAX, "air.max_textures", 128),
        (FLAG_MAX, "air.max_read_write_textures", 8),
        (FLAG_MAX, "air.max_samplers", 16),
    ] {
        let v = m.const_i32(value);
        m.add_module_flag(behaviour, key, v);
    }
    let (a, b, c) = target.air_version;
    let ops = [m.md_i32(a as i32), m.md_i32(b as i32), m.md_i32(c as i32)];
    let node = m.md_tuple(&ops);
    m.add_named_md("air.version", node);
    let (a, b, c) = target.language_version;
    let ops = [
        m.md_string("Metal"),
        m.md_i32(a as i32),
        m.md_i32(b as i32),
        m.md_i32(c as i32),
    ];
    let node = m.md_tuple(&ops);
    m.add_named_md("air.language_version", node);
    m
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrSpace {
    Device = 1,
    Constant = 2,
    Threadgroup = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    fn md(self) -> &'static str {
        match self {
            Access::Read => "air.read",
            Access::Write => "air.write",
            Access::ReadWrite => "air.read_write",
        }
    }
}

/// A texture argument's access, as Metal declares it (texture2d<float> is access::sample).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TexAccess {
    Sample,
    Read,
    Write,
    ReadWrite,
}

impl TexAccess {
    fn md(self) -> &'static str {
        match self {
            TexAccess::Sample => "air.sample",
            TexAccess::Read => "air.read",
            TexAccess::Write => "air.write",
            TexAccess::ReadWrite => "air.read_write",
        }
    }

    /// The access operand the read/write intrinsics take last (sample 0,
    /// read 1, write 2, read_write 3).
    pub fn code(self) -> u32 {
        self as u32
    }

    /// The MSL spelling inside the argument's type name.
    pub fn msl(self) -> &'static str {
        match self {
            TexAccess::Sample => "sample",
            TexAccess::Read => "read",
            TexAccess::Write => "write",
            TexAccess::ReadWrite => "read_write",
        }
    }
}

/// Kernel built-in inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    ThreadPositionInGrid,
    ThreadPositionInThreadgroup,
    ThreadgroupPositionInGrid,
    ThreadIndexInThreadgroup,
    ThreadgroupsPerGrid,
}

impl Builtin {
    fn md(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Builtin::ThreadPositionInGrid => (
                "air.thread_position_in_grid",
                "uint3",
                "mtl_thread_position_in_grid",
            ),
            Builtin::ThreadPositionInThreadgroup => (
                "air.thread_position_in_threadgroup",
                "uint3",
                "mtl_thread_position_in_threadgroup",
            ),
            Builtin::ThreadgroupPositionInGrid => (
                "air.threadgroup_position_in_grid",
                "uint3",
                "mtl_threadgroup_position_in_grid",
            ),
            Builtin::ThreadIndexInThreadgroup => (
                "air.thread_index_in_threadgroup",
                "uint",
                "mtl_thread_index_in_threadgroup",
            ),
            Builtin::ThreadgroupsPerGrid => (
                "air.threadgroups_per_grid",
                "uint3",
                "mtl_threadgroups_per_grid",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelArg {
    /// A buffer at [[buffer(location)]]: a pointer to elem in addrspace.
    Buffer {
        name: String,
        elem: TypeId,
        type_name: String,
        addrspace: AddrSpace,
        access: Access,
        location: u32,
    },
    Builtin(Builtin),
    /// A texture at [[texture(location)]]: a pointer to the opaque handle type in addrspace 1.
    /// type_name is the MSL type, e.g. "texture2d<float, sample>".
    Texture {
        name: String,
        handle: TypeId,
        type_name: String,
        access: TexAccess,
        location: u32,
    },
    /// A sampler at [[sampler(location)]]: a pointer to %struct._sampler_t in addrspace 2.
    Sampler {
        name: String,
        location: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelSig {
    pub name: String,
    pub args: Vec<KernelArg>,
    /// [[max_total_threads_per_threadgroup]]: air.max_work_group_size and the matching
    /// function attribute.
    pub max_work_group_size: Option<u32>,
    /// Mark device buffers noalias and "air-buffer-no-alias", as described in the
    /// LLVM AIR RFC (off by default: unverified on our loader).
    pub buffer_no_alias: bool,
}

/// Allocation size in bytes (rounded to alignment, as LLVM's alloc size and MSL's sizeof: float3
/// is 16) and ABI alignment under DATALAYOUT. One pass over the type table in id order, since
/// every type follows its components, so shared subtypes cost nothing extra.
pub fn size_align(m: &Module, t: TypeId) -> Option<(u64, u64)> {
    let n = (t.0 as usize).checked_add(1)?.min(m.types.len());
    let mut table: Vec<Option<(u64, u64)>> = Vec::with_capacity(n);
    for i in 0..n {
        let get = |x: &TypeId| table.get(x.0 as usize).copied().flatten();
        let v = match &m.types[i] {
            Type::Int(1) | Type::Int(8) => Some((1, 1)),
            Type::Int(16) | Type::Half => Some((2, 2)),
            Type::Int(32) | Type::Float => Some((4, 4)),
            Type::Int(64) | Type::Double | Type::Ptr { .. } => Some((8, 8)),
            Type::Vector { len, elem } => get(elem).and_then(|(es, _)| {
                let bytes = es.checked_mul(u64::from(*len))?;
                let align = bytes.checked_next_power_of_two()?.max(1);
                Some((align, align))
            }),
            Type::Array { len, elem } => {
                get(elem).and_then(|(es, ea)| Some((es.checked_mul(*len)?, ea)))
            }
            Type::Struct { packed, elems, .. } => (|| {
                let mut off = 0u64;
                let mut max_a = 1u64;
                for e in elems {
                    let (s, a) = get(e)?;
                    let a = if *packed { 1 } else { a };
                    off = off.div_ceil(a).checked_mul(a)?.checked_add(s)?;
                    max_a = max_a.max(a);
                }
                Some((off.div_ceil(max_a).checked_mul(max_a)?, max_a))
            })(),
            _ => None,
        };
        table.push(v);
    }
    table.get(t.0 as usize).copied().flatten()
}

/// Define a kernel: the function, its argument metadata and its air.kernel entry. Returns the
/// function; arguments are numbered in sig.args order.
pub fn define_kernel(m: &mut Module, sig: &KernelSig) -> FuncId {
    let i32t = m.i32();
    let uint3 = m.vector(3, i32t);
    let mut params = Vec::new();
    let mut param_attrs = Vec::new();
    let mut arg_md: Vec<MdId> = Vec::new();
    for (i, a) in sig.args.iter().enumerate() {
        let mut ops = vec![m.md_i32(i as i32)];
        match a {
            KernelArg::Buffer {
                name,
                elem,
                type_name,
                addrspace,
                access,
                location,
            } => {
                params.push(m.ptr(*elem, *addrspace as u32));
                let (size, align) = match size_align(m, *elem) {
                    Some((size, align)) => match (i32::try_from(size), i32::try_from(align)) {
                        (Ok(size), Ok(align)) => (size, align),
                        _ => {
                            m.error(format!(
                                "kernel {}: buffer {name} has an element type of 2 GiB or more",
                                sig.name
                            ));
                            (0, 1)
                        }
                    },
                    None => {
                        m.error(format!(
                            "kernel {}: buffer {name} has an unsized element type",
                            sig.name
                        ));
                        (0, 1)
                    }
                };
                let s = |m: &mut Module, x: &str| m.md_string(x);
                ops.push(s(m, "air.buffer"));
                ops.push(s(m, "air.location_index"));
                ops.push(m.md_i32(*location as i32));
                ops.push(m.md_i32(1));
                ops.push(s(m, access.md()));
                ops.push(s(m, "air.address_space"));
                ops.push(m.md_i32(*addrspace as i32));
                ops.push(s(m, "air.arg_type_size"));
                ops.push(m.md_i32(size));
                ops.push(s(m, "air.arg_type_align_size"));
                ops.push(m.md_i32(align));
                ops.push(s(m, "air.arg_type_name"));
                ops.push(s(m, type_name));
                ops.push(s(m, "air.arg_name"));
                ops.push(s(m, name));
                let attrs = if sig.buffer_no_alias && *addrspace == AddrSpace::Device {
                    AttrSet::new(vec![
                        Attr::Enum(EnumAttr::NoAlias),
                        Attr::Str("air-buffer-no-alias".into(), String::new()),
                    ])
                } else {
                    AttrSet::default()
                };
                param_attrs.push(attrs);
            }
            KernelArg::Builtin(b) => {
                let (kind, tname, aname) = b.md();
                params.push(if tname == "uint3" { uint3 } else { i32t });
                for x in [kind, "air.arg_type_name", tname, "air.arg_name", aname] {
                    ops.push(m.md_string(x));
                }
                param_attrs.push(AttrSet::default());
            }
            KernelArg::Texture {
                name,
                handle,
                type_name,
                access,
                location,
            } => {
                if !matches!(m.type_of(*handle), Type::Opaque(_)) {
                    m.error(format!(
                        "kernel {}: texture {name} has a non-opaque handle type",
                        sig.name
                    ));
                }
                params.push(m.ptr(*handle, 1));
                ops.push(m.md_string("air.texture"));
                ops.push(m.md_string("air.location_index"));
                ops.push(m.md_i32(*location as i32));
                ops.push(m.md_i32(1));
                ops.push(m.md_string(access.md()));
                for x in ["air.arg_type_name", type_name, "air.arg_name", name] {
                    ops.push(m.md_string(x));
                }
                param_attrs.push(AttrSet::default());
            }
            KernelArg::Sampler { name, location } => {
                let s = m.opaque("struct._sampler_t");
                params.push(m.ptr(s, 2));
                ops.push(m.md_string("air.sampler"));
                ops.push(m.md_string("air.location_index"));
                ops.push(m.md_i32(*location as i32));
                ops.push(m.md_i32(1));
                for x in ["air.arg_type_name", "sampler", "air.arg_name", name] {
                    ops.push(m.md_string(x));
                }
                param_attrs.push(AttrSet::default());
            }
        }
        arg_md.push(m.md_tuple(&ops));
    }
    let void = m.void();
    let fty = m.function_type(void, params, false);
    let mut attrs = AttrList {
        params: param_attrs,
        ..Default::default()
    };
    if let Some(n) = sig.max_work_group_size {
        attrs.func = AttrSet::new(vec![Attr::Str("max-work-group-size".into(), n.to_string())]);
    }
    let f = m.define(&sig.name, fty, Linkage::External, attrs);
    let fv = m.md_value(Value::Func(f));
    let outputs = m.md_tuple(&[]);
    let inputs = m.md_tuple(&arg_md);
    let mut ops = vec![fv, outputs, inputs];
    if let Some(n) = sig.max_work_group_size {
        let k = m.md_string("air.max_work_group_size");
        let v = m.md_i32(n as i32);
        ops.push(m.md_tuple(&[k, v]));
    }
    let node = m.md_tuple(&ops);
    m.add_named_md("air.kernel", node);
    f
}

/// A threadgroup array: an internal addrspace(3) global, undef-initialised.
pub fn threadgroup_array(
    m: &mut Module,
    name: &str,
    elem: TypeId,
    count: u64,
    align: u32,
) -> Value {
    let ty = m.array(count, elem);
    let init = m.undef(ty);
    let Value::Const(init) = init else {
        return init;
    };
    m.add_global(Global {
        name: name.to_string(),
        ty,
        addrspace: AddrSpace::Threadgroup as u32,
        constant: false,
        init: Some(init),
        linkage: Linkage::Internal,
        align: Some(align),
        unnamed_addr: false,
    })
}

/// Memory flags of air.wg.barrier.
pub const MEM_NONE: u32 = 0;
pub const MEM_DEVICE: u32 = 1;
pub const MEM_THREADGROUP: u32 = 2;
pub const MEM_TEXTURE: u32 = 4;

/// threadgroup_barrier(flags): air.wg.barrier(i32 flags, i32 1).
pub fn wg_barrier(b: &mut FunctionBuilder<'_>, flags: u32) {
    let i32t = b.m.i32();
    let void = b.m.void();
    let fty = b.m.function_type(void, vec![i32t, i32t], false);
    let attrs = AttrList::func(&[
        EnumAttr::Convergent,
        EnumAttr::NoUnwind,
        EnumAttr::WillReturn,
    ]);
    let f = b.m.declare("air.wg.barrier", fty, attrs);
    let a = b.m.const_u32(flags);
    let one = b.m.const_i32(1);
    b.call(f, &[a, one], AttrList::default(), FastMath::NONE);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    UMax,
    UMin,
    SMax,
    SMin,
    Xchg,
}

/// atomic_fetch_<op>_explicit(ptr, val, memory_order_relaxed) on an i32 in device (addrspace 1)
/// or threadgroup (addrspace 3) memory: air.atomic.{global,local}.<op>.{u,s}.i32(ptr, val,
/// i32 order, i32 scope, i1 volatile), the AIR 2.6-2.8 form of our targets
/// (macOS 14 to 26): relaxed order 0, scope 2 for device
/// memory and 1 for threadgroup memory. (AIR 2.9 adds an i32 before the volatile flag; that
/// form is not valid in a 2.6 module.)
pub fn atomic_rmw_i32(b: &mut FunctionBuilder<'_>, op: AtomicOp, ptr: Value, val: Value) -> Value {
    let pt = b.ty_of(ptr);
    let i32t = b.m.i32();
    let (space, scope) = match b.m.pointee(pt) {
        Some((t, 1)) if t == i32t => ("global", 2),
        Some((t, 3)) if t == i32t => ("local", 1),
        _ => {
            b.m.error("atomic_rmw_i32: pointer is not i32 in device or threadgroup memory");
            return b.m.undef(i32t);
        }
    };
    let (opname, sign) = match op {
        AtomicOp::Add => ("add", ".u"),
        AtomicOp::Sub => ("sub", ".u"),
        AtomicOp::And => ("and", ".u"),
        AtomicOp::Or => ("or", ".u"),
        AtomicOp::Xor => ("xor", ".u"),
        AtomicOp::UMax => ("max", ".u"),
        AtomicOp::UMin => ("min", ".u"),
        AtomicOp::SMax => ("max", ".s"),
        AtomicOp::SMin => ("min", ".s"),
        AtomicOp::Xchg => ("xchg", ""),
    };
    let name = format!("air.atomic.{space}.{opname}{sign}.i32");
    let i1 = b.m.i1();
    let fty =
        b.m.function_type(i32t, vec![pt, i32t, i32t, i32t, i1], false);
    let attrs = AttrList {
        func: AttrSet::of(&[EnumAttr::NoUnwind, EnumAttr::WillReturn]),
        params: vec![AttrSet::of(&[EnumAttr::NoCapture])],
        ..Default::default()
    };
    let f = b.m.declare(&name, fty, attrs);
    let order = b.m.const_i32(0);
    let sc = b.m.const_i32(scope);
    let vol = b.m.const_bool(true);
    b.call(
        f,
        &[ptr, val, order, sc, vol],
        AttrList::default(),
        FastMath::NONE,
    )
}

/// Encode modules as a metallib with one bitcode module per function, as Apple's per-function
/// libraries are laid out: every module holds exactly one air.kernel, air.vertex or air.fragment
/// entry, so each function's HASH is the SHA-256 of its own module. (Apple's shared-module
/// libraries carry per-function hashes that are not the module's, so one module shared by several
/// functions under one HASH is never written.)
pub fn metallib(
    mods: &[&Module],
    target: &AirTarget,
    opts: &BitcodeOptions,
) -> Result<Vec<u8>, String> {
    let mut modules = Vec::with_capacity(mods.len());
    let mut functions = Vec::with_capacity(mods.len());
    for (i, m) in mods.iter().enumerate() {
        let mut found = module_functions(m, target, i)?;
        if found.len() != 1 {
            return Err(format!(
                "module {i}: {} entry functions, a metallib module holds exactly one",
                found.len()
            ));
        }
        modules.push(bitcode::write(m, opts).map_err(|e| e.to_string())?);
        functions.append(&mut found);
    }
    if functions.is_empty() {
        return Err("no modules".into());
    }
    let mut names = std::collections::BTreeSet::new();
    if let Some(f) = functions.iter().find(|f| !names.insert(f.name.as_str())) {
        return Err(format!("function {} is in more than one module", f.name));
    }
    metallib::write(&Library {
        header: target.header,
        modules,
        functions,
    })
    .map_err(|e| e.to_string())
}

/// The air.vertex, air.fragment and air.kernel entries of one module, as container functions
/// stored in module `module`.
fn module_functions(
    m: &Module,
    target: &AirTarget,
    module: usize,
) -> Result<Vec<FunctionEntry>, String> {
    let mut functions = Vec::new();
    for (list, kind) in [
        ("air.vertex", FunctionType::Vertex),
        ("air.fragment", FunctionType::Fragment),
        ("air.kernel", FunctionType::Kernel),
    ] {
        let Some((_, nodes)) = m.named_md.iter().find(|(n, _)| n == list) else {
            continue;
        };
        for n in nodes {
            let f = match m.md.get(n.0 as usize) {
                Some(crate::ir::Md::Node { ops, .. }) => ops.first().copied().flatten(),
                _ => None,
            };
            let f = f.and_then(|f| match m.md.get(f.0 as usize) {
                Some(crate::ir::Md::Value(Value::Func(f))) => Some(*f),
                _ => None,
            });
            let Some(f) = f else {
                return Err(format!("!{list}: entry without a function"));
            };
            let v16 = |(a, b, _): (u32, u32, u32)| {
                Ok::<_, String>((
                    u16::try_from(a).map_err(|_| "version above 65535")?,
                    u16::try_from(b).map_err(|_| "version above 65535")?,
                ))
            };
            let Some(func) = m.functions.get(f.0 as usize) else {
                return Err(format!(
                    "!{list}: entry names a function that does not exist"
                ));
            };
            functions.push(FunctionEntry {
                name: func.name.clone(),
                kind,
                air_version: v16(target.air_version)?,
                language_version: v16(target.language_version)?,
                module,
                public_tags: Vec::new(),
                extra_tags: Vec::new(),
            });
        }
    }
    Ok(functions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_sizes() {
        let mut m = Module::new("t", "", DATALAYOUT);
        let f = m.float();
        let v3 = m.vector(3, f);
        let v4 = m.vector(4, f);
        let h = m.half();
        let st = m.struct_type(vec![h, f], false);
        assert_eq!(size_align(&m, v3), Some((16, 16)));
        assert_eq!(size_align(&m, v4), Some((16, 16)));
        assert_eq!(size_align(&m, st), Some((8, 4)));
        let st3 = m.struct_type(vec![v3, f], false);
        assert_eq!(size_align(&m, st3), Some((32, 16)));
        let mut t = f;
        for _ in 0..80 {
            t = m.struct_type(vec![t, t], false);
        }
        assert!(
            !m.errors.is_empty(),
            "the doubling chain hits the type weight cap"
        );
        assert!(size_align(&m, t).is_some());
    }
}
