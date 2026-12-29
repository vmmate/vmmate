//! The LLVM 3.7 IR module inside DXIL, decoded from the bitstream tree: types, globals,
//! functions, constants, metadata, value names, and function bodies as basic blocks of
//! instructions over absolute value IDs.
//!
//! Only what DXIL uses is modelled; anything else in a function body is an error
//! (`Error::Ir`), so later stages never see half-understood code. Every index read from the
//! input is checked; forward references are resolved after the whole function is read.

use crate::Error;
use crate::bitstream::{self, Block, Entry, Record};

pub type TypeId = u32;
pub type ValueId = u32;
pub type MdId = u32;

const MODULE_BLOCK: u32 = 8;
const PARAMATTR_BLOCK: u32 = 9;
const PARAMATTR_GROUP_BLOCK: u32 = 10;
const CONSTANTS_BLOCK: u32 = 11;
const FUNCTION_BLOCK: u32 = 12;
const VALUE_SYMTAB_BLOCK: u32 = 14;
const METADATA_BLOCK: u32 = 15;
const METADATA_ATTACHMENT_BLOCK: u32 = 16;
const TYPE_BLOCK_NEW: u32 = 17;
const USELIST_BLOCK: u32 = 18;
const METADATA_KIND_BLOCK: u32 = 22;

fn err(m: impl Into<String>) -> Error {
    Error::Ir(m.into())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    Void,
    Half,
    Float,
    Double,
    Int(u32),
    Label,
    Metadata,
    Pointer {
        pointee: TypeId,
        addrspace: u32,
    },
    Array {
        len: u64,
        elem: TypeId,
    },
    Vector {
        len: u32,
        elem: TypeId,
    },
    Struct {
        name: Option<String>,
        packed: bool,
        elems: Vec<TypeId>,
    },
    Function {
        vararg: bool,
        ret: TypeId,
        params: Vec<TypeId>,
    },
    Opaque {
        name: Option<String>,
    },
    /// x86_fp80, fp128, ppc_fp128, x86_mmx: never valid in DXIL.
    Unsupported(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    UDiv,
    SDiv,
    URem,
    SRem,
    Shl,
    LShr,
    AShr,
    And,
    Or,
    Xor,
    FAdd,
    FSub,
    FMul,
    FDiv,
    FRem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastOp {
    Trunc,
    ZExt,
    SExt,
    FpToUi,
    FpToSi,
    UiToFp,
    SiToFp,
    FpTrunc,
    FpExt,
    PtrToInt,
    IntToPtr,
    Bitcast,
    AddrSpaceCast,
}

impl CastOp {
    fn from_code(c: u64) -> Option<Self> {
        Some(match c {
            0 => Self::Trunc,
            1 => Self::ZExt,
            2 => Self::SExt,
            3 => Self::FpToUi,
            4 => Self::FpToSi,
            5 => Self::UiToFp,
            6 => Self::SiToFp,
            7 => Self::FpTrunc,
            8 => Self::FpExt,
            9 => Self::PtrToInt,
            10 => Self::IntToPtr,
            11 => Self::Bitcast,
            12 => Self::AddrSpaceCast,
            _ => return None,
        })
    }
}

/// CmpInst predicates (LLVM numbering: FCMP 0..15, ICMP 32..41).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pred(pub u32);

impl Pred {
    pub const FCMP_FALSE: u32 = 0;
    pub const FCMP_OEQ: u32 = 1;
    pub const FCMP_OGT: u32 = 2;
    pub const FCMP_OGE: u32 = 3;
    pub const FCMP_OLT: u32 = 4;
    pub const FCMP_OLE: u32 = 5;
    pub const FCMP_ONE: u32 = 6;
    pub const FCMP_ORD: u32 = 7;
    pub const FCMP_UNO: u32 = 8;
    pub const FCMP_UEQ: u32 = 9;
    pub const FCMP_UGT: u32 = 10;
    pub const FCMP_UGE: u32 = 11;
    pub const FCMP_ULT: u32 = 12;
    pub const FCMP_ULE: u32 = 13;
    pub const FCMP_UNE: u32 = 14;
    pub const FCMP_TRUE: u32 = 15;
    pub const ICMP_EQ: u32 = 32;
    pub const ICMP_NE: u32 = 33;
    pub const ICMP_UGT: u32 = 34;
    pub const ICMP_UGE: u32 = 35;
    pub const ICMP_ULT: u32 = 36;
    pub const ICMP_ULE: u32 = 37;
    pub const ICMP_SGT: u32 = 38;
    pub const ICMP_SGE: u32 = 39;
    pub const ICMP_SLT: u32 = 40;
    pub const ICMP_SLE: u32 = 41;

    pub fn is_float(self) -> bool {
        self.0 <= 15
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmwOp {
    Xchg,
    Add,
    Sub,
    And,
    Nand,
    Or,
    Xor,
    Max,
    Min,
    UMax,
    UMin,
}

/// A constant value.
#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Null,
    Undef,
    /// Integer bits (sign-extended from the type's width into 64 bits).
    Int(i64),
    /// Float bits as stored (16, 32 or 64 bits wide by type).
    Float(u64),
    Aggregate(Vec<ValueId>),
    /// CST_CODE_DATA: elements of an array/vector of ints or floats (raw bits).
    Data(Vec<u64>),
    /// CST_CODE_STRING / CSTRING (the latter without the trailing NUL).
    String(Vec<u8>, bool),
    Cast {
        op: CastOp,
        val: ValueId,
    },
    Gep {
        inbounds: bool,
        ops: Vec<ValueId>,
    },
    Binop {
        op: BinOp,
        l: ValueId,
        r: ValueId,
    },
    Cmp {
        pred: Pred,
        l: ValueId,
        r: ValueId,
    },
    Select {
        c: ValueId,
        t: ValueId,
        f: ValueId,
    },
    /// Constant expressions DXIL never needs (kept so value numbering stays right).
    Other(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlobalVar {
    /// The pointee (value) type.
    pub value_ty: TypeId,
    pub addrspace: u32,
    pub is_const: bool,
    pub init: Option<ValueId>,
    pub align: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ValueKind {
    Global(GlobalVar),
    /// A function declaration or definition (index into `Module::functions`).
    Function(usize),
    Const(Const),
    Arg(u32),
    /// An instruction result: (basic block, instruction index in it).
    Inst(u32, u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    pub ty: TypeId,
    pub kind: ValueKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Binop {
        op: BinOp,
        l: ValueId,
        r: ValueId,
        flags: u64,
    },
    Cast {
        op: CastOp,
        val: ValueId,
    },
    Gep {
        inbounds: bool,
        src_ty: TypeId,
        ptr: ValueId,
        indices: Vec<ValueId>,
    },
    Select {
        cond: ValueId,
        t: ValueId,
        f: ValueId,
    },
    ExtractElt {
        vec: ValueId,
        idx: ValueId,
    },
    InsertElt {
        vec: ValueId,
        elt: ValueId,
        idx: ValueId,
    },
    ShuffleVec {
        a: ValueId,
        b: ValueId,
        mask: ValueId,
    },
    Cmp {
        pred: Pred,
        l: ValueId,
        r: ValueId,
    },
    Ret(Option<ValueId>),
    Br(u32),
    CondBr {
        cond: ValueId,
        t: u32,
        f: u32,
    },
    Switch {
        cond: ValueId,
        default: u32,
        cases: Vec<(i64, u32)>,
    },
    Unreachable,
    Phi {
        incoming: Vec<(ValueId, u32)>,
    },
    Alloca {
        elem_ty: TypeId,
        size: ValueId,
        align: u32,
    },
    Load {
        ptr: ValueId,
        align: u32,
        volatile: bool,
    },
    Store {
        ptr: ValueId,
        val: ValueId,
        align: u32,
        volatile: bool,
    },
    Call {
        callee: ValueId,
        args: Vec<ValueId>,
    },
    ExtractVal {
        agg: ValueId,
        idx: Vec<u32>,
    },
    InsertVal {
        agg: ValueId,
        val: ValueId,
        idx: Vec<u32>,
    },
    AtomicRmw {
        op: RmwOp,
        ptr: ValueId,
        val: ValueId,
    },
    CmpXchg {
        ptr: ValueId,
        cmp: ValueId,
        new: ValueId,
        pair: bool,
    },
    Fence,
}

impl Op {
    pub fn is_terminator(&self) -> bool {
        matches!(
            self,
            Op::Ret(_) | Op::Br(_) | Op::CondBr { .. } | Op::Switch { .. } | Op::Unreachable
        )
    }

    /// Successor blocks of a terminator.
    pub fn successors(&self) -> Vec<u32> {
        match self {
            Op::Br(b) => vec![*b],
            Op::CondBr { t, f, .. } => vec![*t, *f],
            Op::Switch { default, cases, .. } => {
                let mut v = vec![*default];
                v.extend(cases.iter().map(|c| c.1));
                v
            }
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Inst {
    /// The value this instruction defines (None for void results).
    pub result: Option<ValueId>,
    /// The result type (void for none).
    pub ty: TypeId,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BasicBlock {
    pub insts: Vec<Inst>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    /// The function type.
    pub ty: TypeId,
    pub is_proto: bool,
    /// The function's value ID (module level).
    pub value: ValueId,
    /// Present for definitions after parsing.
    pub body: Option<Body>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    pub blocks: Vec<BasicBlock>,
    /// Function-local values (arguments, constants, instruction results), numbered from
    /// `Module::values.len()`.
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Md {
    String(Vec<u8>),
    Value {
        ty: TypeId,
        val: ValueId,
    },
    Node {
        ops: Vec<Option<MdId>>,
        distinct: bool,
    },
    /// Debug-info and other records DXIL translation ignores.
    Other(u32),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Module {
    pub version: u64,
    pub triple: String,
    pub datalayout: String,
    pub types: Vec<Type>,
    pub values: Vec<Value>,
    pub functions: Vec<Function>,
    pub metadata: Vec<Md>,
    pub named_metadata: Vec<(String, Vec<MdId>)>,
    pub md_kinds: Vec<(u64, String)>,
    /// Type -> first id, for [`Module::intern`] (rebuilt when `types` grew elsewhere).
    type_ids: std::collections::HashMap<Type, TypeId>,
    type_ids_len: usize,
}

/// Operand `i` of a record.
fn opn(ops: &[u64], i: usize) -> Result<u64, Error> {
    ops.get(i).copied().ok_or_else(|| err("short record"))
}

/// The operands of a record from `i` on (empty past the end).
fn tail(ops: &[u64], i: usize) -> &[u64] {
    ops.get(i..).unwrap_or(&[])
}

fn chars(ops: &[u64]) -> String {
    ops.iter().map(|&c| char::from(c as u8)).collect()
}

fn decode_signed(v: u64) -> i64 {
    if v & 1 == 0 {
        (v >> 1) as i64
    } else if v != 1 {
        ((v >> 1) as i64).wrapping_neg()
    } else {
        i64::MIN
    }
}

fn binop(code: u64, is_fp: bool) -> Option<BinOp> {
    Some(match (code, is_fp) {
        (0, false) => BinOp::Add,
        (0, true) => BinOp::FAdd,
        (1, false) => BinOp::Sub,
        (1, true) => BinOp::FSub,
        (2, false) => BinOp::Mul,
        (2, true) => BinOp::FMul,
        (3, false) => BinOp::UDiv,
        (4, false) => BinOp::SDiv,
        (4, true) => BinOp::FDiv,
        (5, false) => BinOp::URem,
        (6, false) => BinOp::SRem,
        (6, true) => BinOp::FRem,
        (7, false) => BinOp::Shl,
        (8, false) => BinOp::LShr,
        (9, false) => BinOp::AShr,
        (10, false) => BinOp::And,
        (11, false) => BinOp::Or,
        (12, false) => BinOp::Xor,
        _ => return None,
    })
}

fn rmw(code: u64) -> Option<RmwOp> {
    Some(match code {
        0 => RmwOp::Xchg,
        1 => RmwOp::Add,
        2 => RmwOp::Sub,
        3 => RmwOp::And,
        4 => RmwOp::Nand,
        5 => RmwOp::Or,
        6 => RmwOp::Xor,
        7 => RmwOp::Max,
        8 => RmwOp::Min,
        9 => RmwOp::UMax,
        10 => RmwOp::UMin,
        _ => return None,
    })
}

fn align_of(v: u64) -> Result<u32, Error> {
    if v > 32 {
        return Err(err("alignment exponent"));
    }
    Ok(((1u64 << v) >> 1) as u32)
}

impl Module {
    pub fn ty(&self, t: TypeId) -> &Type {
        // every TypeId in a parsed module is checked against the table
        self.types.get(t as usize).unwrap_or(&Type::Void)
    }

    fn check_ty(&self, t: u64) -> Result<TypeId, Error> {
        if (t as usize) < self.types.len() {
            Ok(t as TypeId)
        } else {
            Err(err(format!("type id {t} out of range")))
        }
    }

    /// Find or append a type (for derived types the reader must create: pointers, cmpxchg
    /// pairs).
    pub fn intern(&mut self, t: Type) -> TypeId {
        // index the types added since the last call (the table may hold duplicates)
        if self.type_ids_len > self.types.len() {
            self.type_ids.clear();
            self.type_ids_len = 0;
        }
        for (i, t) in self.types.iter().enumerate().skip(self.type_ids_len) {
            self.type_ids.entry(t.clone()).or_insert(i as TypeId);
        }
        self.type_ids_len = self.types.len();
        if let Some(&p) = self.type_ids.get(&t) {
            return p;
        }
        let id = self.types.len() as TypeId;
        self.type_ids.insert(t.clone(), id);
        self.types.push(t);
        self.type_ids_len = self.types.len();
        id
    }

    /// Whether `t` is a float type or a vector of floats. Iterative: a hostile type table
    /// may make a vector its own element.
    pub fn is_fp(&self, mut t: TypeId) -> bool {
        for _ in 0..4 {
            match self.ty(t) {
                Type::Half | Type::Float | Type::Double => return true,
                Type::Vector { elem, .. } => t = *elem,
                _ => return false,
            }
        }
        false
    }

    /// The pointee of a pointer type.
    pub fn pointee(&self, t: TypeId) -> Option<TypeId> {
        match self.ty(t) {
            Type::Pointer { pointee, .. } => Some(*pointee),
            _ => None,
        }
    }

    pub fn addrspace(&self, t: TypeId) -> u32 {
        match self.ty(t) {
            Type::Pointer { addrspace, .. } => *addrspace,
            _ => 0,
        }
    }

    /// The scalar element of a vector, or the type itself.
    pub fn scalar(&self, t: TypeId) -> TypeId {
        match self.ty(t) {
            Type::Vector { elem, .. } => *elem,
            _ => t,
        }
    }

    pub fn function_by_name(&self, name: &str) -> Option<&Function> {
        self.functions.iter().find(|f| f.name == name)
    }

    /// The module-level value or, given a body, the function-local one.
    pub fn value<'a>(&'a self, body: Option<&'a Body>, v: ValueId) -> Option<&'a Value> {
        let n = self.values.len();
        if (v as usize) < n {
            self.values.get(v as usize)
        } else {
            body.and_then(|b| b.values.get((v as usize).wrapping_sub(n)))
        }
    }

    pub fn md(&self, id: MdId) -> Option<&Md> {
        self.metadata.get(id as usize)
    }

    pub fn named_md(&self, name: &str) -> Option<&[MdId]> {
        self.named_metadata
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    }
}

/// Parse an LLVM 3.7 bitcode module.
pub fn parse_module(bitcode: &[u8]) -> Result<Module, Error> {
    let blocks = bitstream::parse(bitcode)?;
    let mb = blocks
        .iter()
        .find(|b| b.id == MODULE_BLOCK)
        .ok_or_else(|| err("no module block"))?;
    let mut m = Module::default();
    let mut bodies: Vec<usize> = Vec::new(); // functions with bodies, in record order
    let mut body_blocks: Vec<&Block> = Vec::new();
    let mut deferred_md: Vec<&Block> = Vec::new();
    for e in &mb.entries {
        match e {
            Entry::Block(b) => match b.id {
                TYPE_BLOCK_NEW => parse_types(&mut m, b)?,
                CONSTANTS_BLOCK => {
                    let mut vals = std::mem::take(&mut m.values);
                    parse_constants(&m, b, &mut vals, 0)?;
                    m.values = vals;
                }
                METADATA_BLOCK => deferred_md.push(b),
                METADATA_KIND_BLOCK => parse_md_kinds(&mut m, b),
                VALUE_SYMTAB_BLOCK => parse_module_vst(&mut m, b)?,
                FUNCTION_BLOCK => body_blocks.push(b),
                PARAMATTR_BLOCK | PARAMATTR_GROUP_BLOCK | USELIST_BLOCK => {}
                _ => {}
            },
            Entry::Record(r) => match r.code {
                1 => m.version = r.ops.first().copied().unwrap_or(0),
                2 => m.triple = chars(&r.ops),
                3 => m.datalayout = chars(&r.ops),
                7 => parse_globalvar(&mut m, r)?,
                8 => {
                    if let Some(i) = parse_function_record(&mut m, r)? {
                        bodies.push(i);
                    }
                }
                _ => {}
            },
        }
    }
    if m.version > 1 {
        return Err(err(format!("module version {}", m.version)));
    }
    // metadata may reference any module-level value, so it is read once those exist
    for b in deferred_md {
        parse_metadata(&mut m, b)?;
    }
    if body_blocks.len() != bodies.len() {
        return Err(err(format!(
            "{} function bodies for {} definitions",
            body_blocks.len(),
            bodies.len()
        )));
    }
    for (fi, b) in bodies.into_iter().zip(body_blocks) {
        let body = parse_function_body(&mut m, fi, b)?;
        if let Some(f) = m.functions.get_mut(fi) {
            f.body = Some(body);
        }
    }
    Ok(m)
}

fn parse_types(m: &mut Module, b: &Block) -> Result<(), Error> {
    // one type table, before anything that refers to (or interns) types
    if !m.types.is_empty() {
        return Err(err("type table after types were used"));
    }
    let mut pending_name: Option<String> = None;
    let mut out: Vec<Type> = Vec::new();
    let mut declared: Option<usize> = None;
    for r in b.records() {
        let op = |i: usize| {
            r.ops
                .get(i)
                .copied()
                .ok_or_else(|| err("short type record"))
        };
        let t = match r.code {
            1 => {
                let n = op(0)? as usize;
                if n > 1 << 20 {
                    return Err(err("type table too large"));
                }
                declared = Some(n);
                continue;
            }
            2 => Type::Void,
            3 => Type::Float,
            4 => Type::Double,
            5 => Type::Label,
            6 => Type::Opaque {
                name: pending_name.take(),
            },
            7 => {
                let w = op(0)?;
                if w == 0 || w > 64 {
                    return Err(err(format!("integer width {w}")));
                }
                Type::Int(w as u32)
            }
            8 => Type::Pointer {
                pointee: op(0)? as TypeId,
                addrspace: r.ops.get(1).copied().unwrap_or(0) as u32,
            },
            10 => Type::Half,
            11 => Type::Array {
                len: op(0)?,
                elem: op(1)? as TypeId,
            },
            12 => {
                let n = op(0)?;
                if n == 0 || n > 1 << 16 {
                    return Err(err("vector length"));
                }
                Type::Vector {
                    len: n as u32,
                    elem: op(1)? as TypeId,
                }
            }
            16 => Type::Metadata,
            18 => Type::Struct {
                name: None,
                packed: op(0)? != 0,
                elems: tail(&r.ops, 1).iter().map(|&x| x as TypeId).collect(),
            },
            19 => {
                pending_name = Some(chars(&r.ops));
                continue;
            }
            20 => Type::Struct {
                name: pending_name.take(),
                packed: op(0)? != 0,
                elems: tail(&r.ops, 1).iter().map(|&x| x as TypeId).collect(),
            },
            21 => Type::Function {
                vararg: op(0)? != 0,
                ret: op(1)? as TypeId,
                params: tail(&r.ops, 2).iter().map(|&x| x as TypeId).collect(),
            },
            9 => {
                // FUNCTION_OLD: [vararg, attrid, retty, paramty...]
                Type::Function {
                    vararg: op(0)? != 0,
                    ret: op(2)? as TypeId,
                    params: r
                        .ops
                        .get(3..)
                        .unwrap_or(&[])
                        .iter()
                        .map(|&x| x as TypeId)
                        .collect(),
                }
            }
            13 | 14 | 15 | 17 => Type::Unsupported(r.code),
            c => return Err(err(format!("type code {c}"))),
        };
        out.push(t);
        if out.len() > 1 << 20 {
            return Err(err("type table too large"));
        }
    }
    if let Some(n) = declared
        && n != out.len()
    {
        return Err(err(format!("{} types for NUMENTRY {n}", out.len())));
    }
    let n = out.len() as u64;
    for t in &out {
        let refs: Vec<TypeId> = match t {
            Type::Pointer { pointee, .. } => vec![*pointee],
            Type::Array { elem, .. } | Type::Vector { elem, .. } => vec![*elem],
            Type::Struct { elems, .. } => elems.clone(),
            Type::Function { ret, params, .. } => {
                let mut v = params.clone();
                v.push(*ret);
                v
            }
            _ => Vec::new(),
        };
        if refs.iter().any(|&x| u64::from(x) >= n) {
            return Err(err("type reference out of range"));
        }
    }
    // a type may contain itself only through a pointer (LLVM's named structs): by-value
    // cycles would make every later walk over the type loop
    let mut state = vec![0u8; out.len()]; // 0 new, 1 on stack, 2 done
    for root in 0..out.len() {
        if state.get(root) != Some(&0) {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        if let Some(st) = state.get_mut(root) {
            *st = 1;
        }
        while let Some(&mut (t, ref mut k)) = stack.last_mut() {
            let kids: &[TypeId] = match out.get(t) {
                Some(Type::Array { elem, .. } | Type::Vector { elem, .. }) => {
                    std::slice::from_ref(elem)
                }
                Some(Type::Struct { elems, .. }) => elems,
                _ => &[],
            };
            // every reference was checked against the table above
            if let Some(&c) = kids.get(*k) {
                *k = k.saturating_add(1);
                let c = c as usize;
                match state.get_mut(c) {
                    Some(1) => return Err(err("type contains itself")),
                    Some(st @ 0) => {
                        *st = 1;
                        stack.push((c, 0));
                    }
                    _ => {}
                }
            } else {
                if let Some(st) = state.get_mut(t) {
                    *st = 2;
                }
                stack.pop();
            }
        }
    }
    m.types = out;
    Ok(())
}

fn parse_globalvar(m: &mut Module, r: &Record) -> Result<(), Error> {
    // [ty, isconst|explicit<<1|addrspace<<2, initid, linkage, align, section, ...]
    if r.ops.len() < 6 {
        return Err(err("short global var record"));
    }
    let flags = opn(&r.ops, 1)?;
    let (value_ty, addrspace) = if flags & 2 != 0 {
        (m.check_ty(opn(&r.ops, 0)?)?, (flags >> 2) as u32)
    } else {
        let pt = m.check_ty(opn(&r.ops, 0)?)?;
        match m.ty(pt) {
            Type::Pointer { pointee, addrspace } => (*pointee, *addrspace),
            _ => return Err(err("global var type is not a pointer")),
        }
    };
    let init = match opn(&r.ops, 2)? {
        0 => None,
        v => Some(u32::try_from(v.wrapping_sub(1)).map_err(|_| err("global init id"))?),
    };
    let ty = m.intern(Type::Pointer {
        pointee: value_ty,
        addrspace,
    });
    m.values.push(Value {
        ty,
        kind: ValueKind::Global(GlobalVar {
            value_ty,
            addrspace,
            is_const: flags & 1 != 0,
            init,
            align: align_of(opn(&r.ops, 4)?)?,
        }),
    });
    Ok(())
}

fn parse_function_record(m: &mut Module, r: &Record) -> Result<Option<usize>, Error> {
    if r.ops.len() < 8 {
        return Err(err("short function record"));
    }
    let mut fty = m.check_ty(opn(&r.ops, 0)?)?;
    if let Type::Pointer { pointee, .. } = m.ty(fty) {
        fty = *pointee;
    }
    if !matches!(m.ty(fty), Type::Function { .. }) {
        return Err(err("function record type is not a function"));
    }
    let is_proto = opn(&r.ops, 2)? != 0;
    let ptr = m.intern(Type::Pointer {
        pointee: fty,
        addrspace: 0,
    });
    let value = m.values.len() as ValueId;
    let idx = m.functions.len();
    m.values.push(Value {
        ty: ptr,
        kind: ValueKind::Function(idx),
    });
    m.functions.push(Function {
        name: String::new(),
        ty: fty,
        is_proto,
        value,
        body: None,
    });
    Ok(if is_proto { None } else { Some(idx) })
}

fn parse_module_vst(m: &mut Module, b: &Block) -> Result<(), Error> {
    for r in b.records() {
        let (id, name) = match r.code {
            1 if !r.ops.is_empty() => (opn(&r.ops, 0)?, chars(tail(&r.ops, 1))),
            // VST_CODE_FNENTRY: [valueid, offset, name]
            3 if r.ops.len() >= 2 => (opn(&r.ops, 0)?, chars(tail(&r.ops, 2))),
            _ => continue,
        };
        let name = match &r.blob {
            Some(b) => String::from_utf8_lossy(b).into_owned(),
            None => name,
        };
        if let Some(Value {
            kind: ValueKind::Function(fi),
            ..
        }) = m.values.get(id as usize)
        {
            let fi = *fi;
            if let Some(f) = m.functions.get_mut(fi) {
                f.name = name;
            }
        }
    }
    Ok(())
}

fn parse_md_kinds(m: &mut Module, b: &Block) {
    for r in b.records() {
        if r.code == 6
            && let Some(&k) = r.ops.first()
        {
            m.md_kinds.push((k, chars(tail(&r.ops, 1))));
        }
    }
}

/// Parse a CONSTANTS block, appending to `vals` (whose absolute numbering starts at `base`).
fn parse_constants(m: &Module, b: &Block, vals: &mut Vec<Value>, base: usize) -> Result<(), Error> {
    let first = vals.len();
    parse_constant_records(m, b, vals, base)?;
    check_const_geps(m, vals, base, first)
}

/// Type-check the constant GEPs of one constants block (`vals[first..]`): the result is a
/// pointer, the base operand a pointer, the indices integers, and every operand an earlier
/// value (LLVM enumerates a constant's operands before it), so constant GEPs form a DAG and
/// the translator's walks over them terminate.
fn check_const_geps(m: &Module, vals: &[Value], base: usize, first: usize) -> Result<(), Error> {
    let ty_of = |id: usize| -> Option<TypeId> {
        if id < base {
            m.values.get(id).map(|v| v.ty)
        } else {
            vals.get(id.checked_sub(base)?).map(|v| v.ty)
        }
    };
    for (j, v) in vals.iter().enumerate().skip(first) {
        let ValueKind::Const(Const::Gep { ops, .. }) = &v.kind else {
            continue;
        };
        let own = base.checked_add(j).ok_or_else(|| err("constant id"))?;
        if !matches!(m.ty(v.ty), Type::Pointer { .. }) {
            return Err(err("constant GEP of a non-pointer type"));
        }
        let Some((&p, idx)) = ops.split_first() else {
            return Err(err("constant GEP without operands"));
        };
        for (k, &o) in std::iter::once(&p).chain(idx).enumerate() {
            if o as usize >= own {
                return Err(err("constant GEP operand is not an earlier value"));
            }
            let t = ty_of(o as usize).ok_or_else(|| err("constant GEP operand"))?;
            let ok = if k == 0 {
                matches!(m.ty(t), Type::Pointer { .. })
            } else {
                matches!(m.ty(m.scalar(t)), Type::Int(_))
            };
            if !ok {
                return Err(err("constant GEP operand type"));
            }
        }
    }
    Ok(())
}

fn parse_constant_records(
    m: &Module,
    b: &Block,
    vals: &mut Vec<Value>,
    base: usize,
) -> Result<(), Error> {
    let mut cur: Option<TypeId> = None;
    for r in b.records() {
        if r.code == 1 {
            cur = Some(m.check_ty(*r.ops.first().ok_or_else(|| err("SETTYPE"))?)?);
            continue;
        }
        let ty = cur.ok_or_else(|| err("constant before SETTYPE"))?;
        let op = |i: usize| {
            r.ops
                .get(i)
                .copied()
                .ok_or_else(|| err("short constant record"))
        };
        let id = |v: u64| u32::try_from(v).map_err(|_| err("constant operand id"));
        let c = match r.code {
            2 => Const::Null,
            3 => Const::Undef,
            4 => {
                let v = decode_signed(op(0)?);
                Const::Int(match m.ty(ty) {
                    Type::Int(w) if *w < 64 => {
                        let s = 64u32.wrapping_sub(*w);
                        v.wrapping_shl(s).wrapping_shr(s)
                    }
                    _ => v,
                })
            }
            5 => Const::Int(decode_signed(op(0)?)),
            6 => Const::Float(op(0)?),
            7 => Const::Aggregate(r.ops.iter().map(|&v| id(v)).collect::<Result<_, _>>()?),
            8 => Const::String(r.ops.iter().map(|&c| c as u8).collect(), false),
            9 => Const::String(r.ops.iter().map(|&c| c as u8).collect(), true),
            10 => {
                let is_fp = m.is_fp(ty);
                Const::Binop {
                    op: binop(op(0)?, is_fp).ok_or_else(|| err("CE binop"))?,
                    l: id(op(1)?)?,
                    r: id(op(2)?)?,
                }
            }
            11 => Const::Cast {
                op: CastOp::from_code(op(0)?).ok_or_else(|| err("CE cast"))?,
                val: id(op(2)?)?,
            },
            12 | 20 => {
                let start = r.ops.len() % 2;
                let mut ops = Vec::new();
                for [t, v] in tail(&r.ops, start).as_chunks::<2>().0 {
                    m.check_ty(*t)?;
                    ops.push(id(*v)?);
                }
                Const::Gep {
                    inbounds: r.code == 20,
                    ops,
                }
            }
            13 => Const::Select {
                c: id(op(0)?)?,
                t: id(op(1)?)?,
                f: id(op(2)?)?,
            },
            17 => Const::Cmp {
                l: id(op(1)?)?,
                r: id(op(2)?)?,
                pred: Pred(op(3)? as u32),
            },
            22 => Const::Data(r.ops.clone()),
            c => Const::Other(c),
        };
        vals.push(Value {
            ty,
            kind: ValueKind::Const(c),
        });
        if base.saturating_add(vals.len()) > u32::MAX as usize / 2 {
            return Err(err("too many values"));
        }
    }
    Ok(())
}

fn md_assigns(code: u32) -> bool {
    matches!(code, 1 | 2 | 3 | 5 | 7 | 8 | 9 | 12..=32)
}

fn parse_metadata(m: &mut Module, b: &Block) -> Result<(), Error> {
    let recs: Vec<&Record> = b.records().collect();
    let mut i = 0usize;
    while let Some(&r) = recs.get(i) {
        i = i.saturating_add(1);
        match r.code {
            1 => m.metadata.push(Md::String(
                r.blob
                    .clone()
                    .unwrap_or_else(|| r.ops.iter().map(|&c| c as u8).collect()),
            )),
            2 => {
                if r.ops.len() != 2 {
                    return Err(err("METADATA_VALUE"));
                }
                m.metadata.push(Md::Value {
                    ty: m.check_ty(opn(&r.ops, 0)?)?,
                    val: u32::try_from(opn(&r.ops, 1)?).map_err(|_| err("metadata value id"))?,
                });
            }
            3 | 5 => {
                let ops = r
                    .ops
                    .iter()
                    .map(|&v| {
                        if v == 0 {
                            Ok(None)
                        } else {
                            u32::try_from(v.wrapping_sub(1))
                                .map(Some)
                                .map_err(|_| err("md id"))
                        }
                    })
                    .collect::<Result<_, _>>()?;
                m.metadata.push(Md::Node {
                    ops,
                    distinct: r.code == 5,
                });
            }
            4 => {
                let name = chars(&r.ops);
                let next = recs.get(i).ok_or_else(|| err("METADATA_NAME at the end"))?;
                if next.code != 10 {
                    return Err(err("METADATA_NAME not followed by NAMED_NODE"));
                }
                i = i.saturating_add(1);
                let ids = next
                    .ops
                    .iter()
                    .map(|&v| u32::try_from(v).map_err(|_| err("md id")))
                    .collect::<Result<_, _>>()?;
                m.named_metadata.push((name, ids));
            }
            6 => {
                if !r.ops.is_empty() {
                    m.md_kinds.push((opn(&r.ops, 0)?, chars(tail(&r.ops, 1))));
                }
            }
            c if md_assigns(c) => m.metadata.push(Md::Other(c)),
            _ => {}
        }
        if m.metadata.len() > 1 << 24 {
            return Err(err("too much metadata"));
        }
    }
    // check node references
    let n = m.metadata.len() as u32;
    for md in &m.metadata {
        if let Md::Node { ops, .. } = md
            && ops.iter().flatten().any(|&x| x >= n)
        {
            return Err(err("metadata node reference out of range"));
        }
    }
    if m.named_metadata
        .iter()
        .any(|(_, v)| v.iter().any(|&x| x >= n))
    {
        return Err(err("named metadata reference out of range"));
    }
    Ok(())
}

/// Function body reader state.
struct FnReader<'m> {
    m: &'m mut Module,
    /// Absolute ID of the first function-local value.
    base: u32,
    values: Vec<Value>,
    /// Types promised for forward references: (value id, type).
    /// Forward references and their promised types (hashed: a body may have a million).
    fwd: std::collections::HashMap<ValueId, TypeId>,
    relative: bool,
}

impl FnReader<'_> {
    fn next_id(&self) -> u32 {
        // value counts are capped far below u32::MAX (parse_constants, DECLAREBLOCKS)
        self.base.wrapping_add(self.values.len() as u32)
    }

    fn type_of(&self, v: ValueId) -> Option<TypeId> {
        if v < self.base {
            return self.m.values.get(v as usize).map(|x| x.ty);
        }
        if let Some(x) = self.values.get(v.wrapping_sub(self.base) as usize) {
            return Some(x.ty);
        }
        self.fwd.get(&v).copied()
    }

    fn abs(&self, rel: u64) -> Result<ValueId, Error> {
        if self.relative {
            let id = self.next_id().wrapping_sub(rel as u32);
            Ok(id)
        } else {
            u32::try_from(rel).map_err(|_| err("value id"))
        }
    }

    /// getValueTypePair: a (relative) value, followed by its type if it is a forward reference.
    fn value_type_pair(&mut self, ops: &[u64], i: &mut usize) -> Result<(ValueId, TypeId), Error> {
        let raw = *ops.get(*i).ok_or_else(|| err("short instruction record"))?;
        *i = i.saturating_add(1);
        let v = self.abs(raw)?;
        if v < self.next_id() {
            let t = self
                .type_of(v)
                .ok_or_else(|| err("value id out of range"))?;
            Ok((v, t))
        } else {
            let t = self
                .m
                .check_ty(*ops.get(*i).ok_or_else(|| err("forward ref without type"))?)?;
            *i = i.saturating_add(1);
            self.promise(v, t)?;
            Ok((v, t))
        }
    }

    /// popValue: a (relative) value of a known type.
    fn pop_value(&mut self, ops: &[u64], i: &mut usize, ty: TypeId) -> Result<ValueId, Error> {
        let raw = *ops.get(*i).ok_or_else(|| err("short instruction record"))?;
        *i = i.saturating_add(1);
        let v = self.abs(raw)?;
        if v >= self.next_id() {
            self.promise(v, ty)?;
        }
        Ok(v)
    }

    fn promise(&mut self, v: ValueId, t: TypeId) -> Result<(), Error> {
        if self.fwd.len() > 1 << 20 {
            return Err(err("too many forward references"));
        }
        self.fwd.entry(v).or_insert(t);
        Ok(())
    }
}

fn parse_function_body(m: &mut Module, fi: usize, b: &Block) -> Result<Body, Error> {
    let fty = m.functions.get(fi).ok_or_else(|| err("function index"))?.ty;
    let params = match m.ty(fty) {
        Type::Function { params, .. } => params.clone(),
        _ => return Err(err("function type")),
    };
    let base = m.values.len() as u32;
    let relative = m.version >= 1;
    let mut r = FnReader {
        m,
        base,
        values: Vec::new(),
        fwd: std::collections::HashMap::new(),
        relative,
    };
    for (i, p) in params.iter().enumerate() {
        r.values.push(Value {
            ty: *p,
            kind: ValueKind::Arg(i as u32),
        });
    }
    let mut blocks: Vec<BasicBlock> = Vec::new();
    let mut nblocks: Option<usize> = None;
    let mut cur = 0usize;
    for e in &b.entries {
        let rec = match e {
            Entry::Block(sb) => {
                match sb.id {
                    CONSTANTS_BLOCK => {
                        let mut vals = std::mem::take(&mut r.values);
                        parse_constants(r.m, sb, &mut vals, base as usize)?;
                        r.values = vals;
                    }
                    METADATA_BLOCK => {
                        // function-local metadata: numbered after module metadata
                        parse_metadata(r.m, sb)?;
                    }
                    VALUE_SYMTAB_BLOCK | METADATA_ATTACHMENT_BLOCK | USELIST_BLOCK => {}
                    _ => {}
                }
                continue;
            }
            Entry::Record(rec) => rec,
        };
        if rec.code == 1 {
            let n = *rec.ops.first().ok_or_else(|| err("DECLAREBLOCKS"))? as usize;
            if n == 0 || n > (1 << 20) || n > b.entries.len() {
                return Err(err("block count"));
            }
            nblocks = Some(n);
            blocks = vec![BasicBlock::default(); n];
            continue;
        }
        // debug locations and other non-instruction records
        if matches!(rec.code, 33 | 35) {
            continue;
        }
        let n = nblocks.ok_or_else(|| err("instruction before DECLAREBLOCKS"))?;
        if cur >= n {
            return Err(err("instruction after the last block"));
        }
        let (op, ty) = decode_inst(&mut r, rec, n)?;
        let void = matches!(r.m.ty(ty), Type::Void);
        let result = if void {
            None
        } else {
            let id = r.next_id();
            let at = blocks.get(cur).map_or(0, |b| b.insts.len());
            r.values.push(Value {
                ty,
                kind: ValueKind::Inst(cur as u32, at as u32),
            });
            Some(id)
        };
        let term = op.is_terminator();
        blocks
            .get_mut(cur)
            .ok_or_else(|| err("instruction after the last block"))?
            .insts
            .push(Inst { result, ty, op });
        if term {
            cur = cur.saturating_add(1);
        }
    }
    let n = nblocks.ok_or_else(|| err("function without blocks"))?;
    if cur != n {
        return Err(err("function ends inside a block"));
    }
    // resolve forward references
    let total = r.next_id();
    for (v, t) in &r.fwd {
        if *v >= total {
            return Err(err("forward reference never defined"));
        }
        let actual = r.type_of(*v).ok_or_else(|| err("forward reference"))?;
        if actual != *t {
            return Err(err("forward reference type mismatch"));
        }
    }
    // every operand must name a defined value
    let check = |v: ValueId| -> Result<(), Error> {
        if v < total {
            Ok(())
        } else {
            Err(err(format!("value {v} out of range")))
        }
    };
    for bb in &blocks {
        for inst in &bb.insts {
            for v in operands(&inst.op) {
                check(v)?;
            }
            for s in inst.op.successors() {
                if s as usize >= n {
                    return Err(err("branch target out of range"));
                }
            }
            if let Op::Phi { incoming } = &inst.op
                && incoming.iter().any(|(_, b)| *b as usize >= n)
            {
                return Err(err("phi block out of range"));
            }
        }
    }
    Ok(Body {
        blocks,
        values: r.values,
    })
}

/// The value operands of an instruction.
pub fn operands(op: &Op) -> Vec<ValueId> {
    match op {
        Op::Binop { l, r, .. } | Op::Cmp { l, r, .. } => vec![*l, *r],
        Op::Cast { val, .. } => vec![*val],
        Op::Gep { ptr, indices, .. } => {
            let mut v = vec![*ptr];
            v.extend(indices);
            v
        }
        Op::Select { cond, t, f } => vec![*cond, *t, *f],
        Op::ExtractElt { vec, idx } => vec![*vec, *idx],
        Op::InsertElt { vec, elt, idx } => vec![*vec, *elt, *idx],
        Op::ShuffleVec { a, b, mask } => vec![*a, *b, *mask],
        Op::Ret(v) => v.iter().copied().collect(),
        Op::Br(_) | Op::Unreachable | Op::Fence => Vec::new(),
        Op::CondBr { cond, .. } => vec![*cond],
        Op::Switch { cond, .. } => vec![*cond],
        Op::Phi { incoming } => incoming.iter().map(|x| x.0).collect(),
        Op::Alloca { size, .. } => vec![*size],
        Op::Load { ptr, .. } => vec![*ptr],
        Op::Store { ptr, val, .. } => vec![*ptr, *val],
        Op::Call { callee, args } => {
            let mut v = vec![*callee];
            v.extend(args);
            v
        }
        Op::ExtractVal { agg, .. } => vec![*agg],
        Op::InsertVal { agg, val, .. } => vec![*agg, *val],
        Op::AtomicRmw { ptr, val, .. } => vec![*ptr, *val],
        Op::CmpXchg { ptr, cmp, new, .. } => vec![*ptr, *cmp, *new],
    }
}

/// The element type selected by aggregate indices (extractvalue / insertvalue).
fn aggregate_elem(m: &Module, mut t: TypeId, idx: &[u32]) -> Result<TypeId, Error> {
    for &i in idx {
        t = match m.ty(t) {
            Type::Struct { elems, .. } => {
                *elems.get(i as usize).ok_or_else(|| err("struct index"))?
            }
            Type::Array { elem, len } => {
                if u64::from(i) >= *len {
                    return Err(err("array index"));
                }
                *elem
            }
            _ => return Err(err("aggregate index into a non-aggregate")),
        };
    }
    Ok(t)
}

/// The constant integer value of `v`, if it is one.
pub fn const_int(m: &Module, body: Option<&Body>, v: ValueId) -> Option<i64> {
    match &m.value(body, v)?.kind {
        ValueKind::Const(Const::Int(x)) => Some(*x),
        ValueKind::Const(Const::Null) => match m.ty(m.value(body, v)?.ty) {
            Type::Int(_) => Some(0),
            _ => None,
        },
        _ => None,
    }
}

/// [`const_int`], also through integer arithmetic on constants: `add`, `sub`, `mul`, `shl`,
/// `lshr`, `ashr`, `and`, `or`, `xor` and `zext` / `sext` / `trunc`, at the instructions'
/// widths (LLVM's wrapping semantics; a shift by the width or more is poison and is not
/// folded). DXC leaves constant constant-buffer offsets as such chains (`(128 + 0) >> 4`).
/// Pure: the value is that of the instruction wherever it runs. `depth` bounds the walk.
pub fn fold_int(m: &Module, body: Option<&Body>, v: ValueId) -> Option<i64> {
    // a node budget besides the depth: a shared DAG (v1 = v0 + v0, v2 = v1 + v1, ...)
    // would otherwise cost 2^depth visits per query
    fold_int_at(m, body, v, 16, &mut 64)
}

fn fold_int_at(
    m: &Module,
    body: Option<&Body>,
    v: ValueId,
    depth: u32,
    budget: &mut u32,
) -> Option<i64> {
    *budget = budget.checked_sub(1)?;
    if let Some(c) = const_int(m, body, v) {
        return Some(c);
    }
    let depth = depth.checked_sub(1)?;
    let val = m.value(body, v)?;
    let ValueKind::Inst(b, i) = val.kind else {
        return None;
    };
    let Type::Int(w) = *m.ty(val.ty) else {
        return None;
    };
    if w == 0 || w > 64 {
        return None;
    }
    // w in 1..=64
    let mask = u64::MAX.checked_shr(64u32.saturating_sub(w)).unwrap_or(0);
    let sign = 1u64.checked_shl(w.saturating_sub(1)).unwrap_or(0);
    // the value's bits at width w, and back to const_int's sign-extended form
    let bits = |x: i64| x as u64 & mask;
    let sext = |x: u64| -> i64 {
        let x = x & mask;
        if w < 64 && x & sign != 0 {
            (x | !mask) as i64
        } else {
            x as i64
        }
    };
    let inst = body?.blocks.get(b as usize)?.insts.get(i as usize)?;
    match &inst.op {
        Op::Binop { op, l, r, .. } => {
            let a = bits(fold_int_at(m, body, *l, depth, budget)?);
            let c = bits(fold_int_at(m, body, *r, depth, budget)?);
            let x = match op {
                BinOp::Add => a.wrapping_add(c),
                BinOp::Sub => a.wrapping_sub(c),
                BinOp::Mul => a.wrapping_mul(c),
                BinOp::And => a & c,
                BinOp::Or => a | c,
                BinOp::Xor => a ^ c,
                BinOp::Shl if c < u64::from(w) => a << c,
                BinOp::LShr if c < u64::from(w) => a >> c,
                BinOp::AShr if c < u64::from(w) => (sext(a) >> c) as u64,
                _ => return None,
            };
            Some(sext(x))
        }
        Op::Cast { op, val: src } => {
            let sv = m.value(body, *src)?;
            let Type::Int(sw) = *m.ty(sv.ty) else {
                return None;
            };
            if sw == 0 || sw > 64 {
                return None;
            }
            let x = fold_int_at(m, body, *src, depth, budget)?;
            let smask = u64::MAX.checked_shr(64u32.saturating_sub(sw)).unwrap_or(0);
            match op {
                // const_int values are sign-extended from their width already
                CastOp::SExt | CastOp::Trunc => Some(sext(x as u64)),
                CastOp::ZExt => Some(sext(x as u64 & smask)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn gep_result(
    r: &mut FnReader,
    src_ty: TypeId,
    ptr_ty: TypeId,
    idx: &[ValueId],
) -> Result<TypeId, Error> {
    let addrspace = r.m.addrspace(ptr_ty);
    let mut t = src_ty;
    for &i in idx.iter().skip(1) {
        t = match r.m.ty(t).clone() {
            Type::Struct { elems, .. } => {
                let k =
                    const_int_local(r, i).ok_or_else(|| err("struct GEP index not constant"))?;
                *elems
                    .get(usize::try_from(k).map_err(|_| err("struct GEP index"))?)
                    .ok_or_else(|| err("struct GEP index"))?
            }
            Type::Array { elem, .. } | Type::Vector { elem, .. } => elem,
            _ => return Err(err("GEP into a non-aggregate")),
        };
    }
    Ok(r.m.intern(Type::Pointer {
        pointee: t,
        addrspace,
    }))
}

fn const_int_local(r: &FnReader, v: ValueId) -> Option<i64> {
    let val = if v < r.base {
        r.m.values.get(v as usize)?
    } else {
        r.values.get(v.wrapping_sub(r.base) as usize)?
    };
    match &val.kind {
        ValueKind::Const(Const::Int(x)) => Some(*x),
        ValueKind::Const(Const::Null) => Some(0),
        _ => None,
    }
}

fn decode_inst(r: &mut FnReader, rec: &Record, nblocks: usize) -> Result<(Op, TypeId), Error> {
    let ops = &rec.ops;
    let mut i = 0usize;
    let get = |k: usize| {
        ops.get(k)
            .copied()
            .ok_or_else(|| err("short instruction record"))
    };
    let bb = |v: u64| -> Result<u32, Error> {
        if (v as usize) < nblocks {
            Ok(v as u32)
        } else {
            Err(err("block id out of range"))
        }
    };
    let void = r.m.intern(Type::Void);
    Ok(match rec.code {
        2 => {
            let (l, lt) = r.value_type_pair(ops, &mut i)?;
            let rr = r.pop_value(ops, &mut i, lt)?;
            let code = get(i)?;
            let flags = ops.get(i.saturating_add(1)).copied().unwrap_or(0);
            let op = binop(code, r.m.is_fp(lt)).ok_or_else(|| err(format!("binop {code}")))?;
            (
                Op::Binop {
                    op,
                    l,
                    r: rr,
                    flags,
                },
                lt,
            )
        }
        3 => {
            let (val, _) = r.value_type_pair(ops, &mut i)?;
            let to = r.m.check_ty(get(i)?)?;
            let op =
                CastOp::from_code(get(i.saturating_add(1))?).ok_or_else(|| err("cast opcode"))?;
            (Op::Cast { op, val }, to)
        }
        43 => {
            let inbounds = get(0)? != 0;
            let src_ty = r.m.check_ty(get(1)?)?;
            i = 2;
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let mut indices = Vec::new();
            while i < ops.len() {
                indices.push(r.value_type_pair(ops, &mut i)?.0);
            }
            if indices.is_empty() {
                return Err(err("GEP without indices"));
            }
            let ty = gep_result(r, src_ty, pt, &indices)?;
            (
                Op::Gep {
                    inbounds,
                    src_ty,
                    ptr,
                    indices,
                },
                ty,
            )
        }
        4 | 30 => {
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let src_ty =
                r.m.pointee(pt)
                    .ok_or_else(|| err("GEP base not a pointer"))?;
            let mut indices = Vec::new();
            while i < ops.len() {
                indices.push(r.value_type_pair(ops, &mut i)?.0);
            }
            if indices.is_empty() {
                return Err(err("GEP without indices"));
            }
            let ty = gep_result(r, src_ty, pt, &indices)?;
            (
                Op::Gep {
                    inbounds: rec.code == 30,
                    src_ty,
                    ptr,
                    indices,
                },
                ty,
            )
        }
        5 => {
            // old SELECT: [ty, opval, opval, opval] with i1 condition
            let (t, tt) = r.value_type_pair(ops, &mut i)?;
            let f = r.pop_value(ops, &mut i, tt)?;
            let b1 = r.m.intern(Type::Int(1));
            let cond = r.pop_value(ops, &mut i, b1)?;
            (Op::Select { cond, t, f }, tt)
        }
        29 => {
            let (t, tt) = r.value_type_pair(ops, &mut i)?;
            let f = r.pop_value(ops, &mut i, tt)?;
            let (cond, _) = r.value_type_pair(ops, &mut i)?;
            (Op::Select { cond, t, f }, tt)
        }
        6 => {
            let (vec, vt) = r.value_type_pair(ops, &mut i)?;
            let (idx, _) = r.value_type_pair(ops, &mut i)?;
            let et = match r.m.ty(vt) {
                Type::Vector { elem, .. } => *elem,
                _ => return Err(err("extractelement of a non-vector")),
            };
            (Op::ExtractElt { vec, idx }, et)
        }
        7 => {
            let (vec, vt) = r.value_type_pair(ops, &mut i)?;
            let et = match r.m.ty(vt) {
                Type::Vector { elem, .. } => *elem,
                _ => return Err(err("insertelement into a non-vector")),
            };
            let elt = r.pop_value(ops, &mut i, et)?;
            let (idx, _) = r.value_type_pair(ops, &mut i)?;
            (Op::InsertElt { vec, elt, idx }, vt)
        }
        8 => {
            let (a, at) = r.value_type_pair(ops, &mut i)?;
            let b = r.pop_value(ops, &mut i, at)?;
            let (mask, mt) = r.value_type_pair(ops, &mut i)?;
            let et = r.m.scalar(at);
            let n = match r.m.ty(mt) {
                Type::Vector { len, .. } => *len,
                _ => return Err(err("shufflevector mask")),
            };
            let ty = r.m.intern(Type::Vector { len: n, elem: et });
            (Op::ShuffleVec { a, b, mask }, ty)
        }
        9 | 28 => {
            let (l, lt) = r.value_type_pair(ops, &mut i)?;
            let rr = r.pop_value(ops, &mut i, lt)?;
            let pred = Pred(get(i)? as u32);
            if !(pred.0 <= 15 || (32..=41).contains(&pred.0)) {
                return Err(err("compare predicate"));
            }
            let b1 = r.m.intern(Type::Int(1));
            let ty = match r.m.ty(lt) {
                Type::Vector { len, .. } => {
                    let len = *len;
                    r.m.intern(Type::Vector { len, elem: b1 })
                }
                _ => b1,
            };
            (Op::Cmp { pred, l, r: rr }, ty)
        }
        10 => {
            if ops.is_empty() {
                (Op::Ret(None), void)
            } else {
                let (v, _) = r.value_type_pair(ops, &mut i)?;
                (Op::Ret(Some(v)), void)
            }
        }
        11 => match ops.len() {
            1 => (Op::Br(bb(opn(ops, 0)?)?), void),
            3 => {
                let b1 = r.m.intern(Type::Int(1));
                i = 2;
                let cond = r.pop_value(ops, &mut i, b1)?;
                (
                    Op::CondBr {
                        cond,
                        t: bb(opn(ops, 0)?)?,
                        f: bb(opn(ops, 1)?)?,
                    },
                    void,
                )
            }
            _ => return Err(err("br record")),
        },
        12 => {
            if get(0)? >> 16 == 0x4B5 {
                return Err(err("case-range switch format"));
            }
            let opty = r.m.check_ty(get(0)?)?;
            i = 1;
            let cond = r.pop_value(ops, &mut i, opty)?;
            let default = bb(get(2)?)?;
            let mut cases = Vec::new();
            let mut k = 3;
            while k < ops.len() {
                let cv = u32::try_from(get(k)?).map_err(|_| err("case value id"))?;
                let target = bb(get(k.saturating_add(1))?)?;
                let v = const_int_local(r, cv).ok_or_else(|| err("switch case not a constant"))?;
                cases.push((v, target));
                k = k.saturating_add(2);
            }
            (
                Op::Switch {
                    cond,
                    default,
                    cases,
                },
                void,
            )
        }
        15 => (Op::Unreachable, void),
        16 => {
            if ops.is_empty() || !ops.len().saturating_sub(1).is_multiple_of(2) {
                return Err(err("phi record"));
            }
            let ty = r.m.check_ty(opn(ops, 0)?)?;
            let mut incoming = Vec::with_capacity(ops.len().saturating_sub(1) / 2);
            let mut k = 1;
            while k < ops.len() {
                let v = if r.relative {
                    r.next_id().wrapping_sub(decode_signed(opn(ops, k)?) as u32)
                } else {
                    u32::try_from(opn(ops, k)?).map_err(|_| err("phi value id"))?
                };
                if v >= r.next_id() {
                    r.promise(v, ty)?;
                }
                incoming.push((v, bb(get(k.saturating_add(1))?)?));
                k = k.saturating_add(2);
            }
            (Op::Phi { incoming }, ty)
        }
        19 => {
            if ops.len() != 4 {
                return Err(err("alloca record"));
            }
            let a = opn(ops, 3)?;
            let explicit = a & (1 << 6) != 0;
            let t = r.m.check_ty(opn(ops, 0)?)?;
            let elem_ty = if explicit {
                t
            } else {
                r.m.pointee(t).ok_or_else(|| err("old-style alloca type"))?
            };
            r.m.check_ty(opn(ops, 1)?)?;
            let size = u32::try_from(opn(ops, 2)?).map_err(|_| err("alloca size id"))?;
            let align = align_of(a & !((1 << 5) | (1 << 6)))?;
            let ty = r.m.intern(Type::Pointer {
                pointee: elem_ty,
                addrspace: 0,
            });
            (
                Op::Alloca {
                    elem_ty,
                    size,
                    align,
                },
                ty,
            )
        }
        20 => {
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let ty = if i.saturating_add(3) == ops.len() {
                let t = r.m.check_ty(opn(ops, i)?)?;
                i = i.saturating_add(1);
                t
            } else if i.saturating_add(2) == ops.len() {
                r.m.pointee(pt)
                    .ok_or_else(|| err("load from a non-pointer"))?
            } else {
                return Err(err("load record"));
            };
            (
                Op::Load {
                    ptr,
                    align: align_of(opn(ops, i)?)?,
                    volatile: opn(ops, i.saturating_add(1))? != 0,
                },
                ty,
            )
        }
        44 | 24 => {
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let val = if rec.code == 44 {
                r.value_type_pair(ops, &mut i)?.0
            } else {
                let et =
                    r.m.pointee(pt)
                        .ok_or_else(|| err("store to a non-pointer"))?;
                r.pop_value(ops, &mut i, et)?
            };
            if i.saturating_add(2) != ops.len() {
                return Err(err("store record"));
            }
            (
                Op::Store {
                    ptr,
                    val,
                    align: align_of(opn(ops, i)?)?,
                    volatile: opn(ops, i.saturating_add(1))? != 0,
                },
                void,
            )
        }
        34 => {
            // [paramattrs, cc, fnty?, fnid, args...]
            i = 2;
            let cc = get(1)?;
            let explicit = if cc >> 15 & 1 != 0 {
                let t = r.m.check_ty(get(2)?)?;
                i = 3;
                Some(t)
            } else {
                None
            };
            let (callee, ct) = r.value_type_pair(ops, &mut i)?;
            let fty = match explicit {
                Some(t) => t,
                None => r.m.pointee(ct).ok_or_else(|| err("callee not a pointer"))?,
            };
            let (params, ret, vararg) = match r.m.ty(fty) {
                Type::Function {
                    params,
                    ret,
                    vararg,
                } => (params.clone(), *ret, *vararg),
                _ => return Err(err("call of a non-function type")),
            };
            let mut args = Vec::with_capacity(params.len());
            for p in params {
                if matches!(r.m.ty(p), Type::Label) {
                    return Err(err("label call argument"));
                }
                args.push(r.pop_value(ops, &mut i, p)?);
            }
            if vararg {
                while i < ops.len() {
                    args.push(r.value_type_pair(ops, &mut i)?.0);
                }
            } else if i != ops.len() {
                return Err(err("call argument count"));
            }
            (Op::Call { callee, args }, ret)
        }
        26 => {
            let (agg, at) = r.value_type_pair(ops, &mut i)?;
            let idx: Vec<u32> = tail(ops, i)
                .iter()
                .map(|&x| u32::try_from(x).map_err(|_| err("extractvalue index")))
                .collect::<Result<_, _>>()?;
            if idx.is_empty() {
                return Err(err("extractvalue without indices"));
            }
            let ty = aggregate_elem(r.m, at, &idx)?;
            (Op::ExtractVal { agg, idx }, ty)
        }
        27 => {
            let (agg, at) = r.value_type_pair(ops, &mut i)?;
            let (val, _) = r.value_type_pair(ops, &mut i)?;
            let idx: Vec<u32> = tail(ops, i)
                .iter()
                .map(|&x| u32::try_from(x).map_err(|_| err("insertvalue index")))
                .collect::<Result<_, _>>()?;
            if idx.is_empty() {
                return Err(err("insertvalue without indices"));
            }
            aggregate_elem(r.m, at, &idx)?;
            (Op::InsertVal { agg, val, idx }, at)
        }
        38 => {
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let et =
                r.m.pointee(pt)
                    .ok_or_else(|| err("atomicrmw on a non-pointer"))?;
            let val = r.pop_value(ops, &mut i, et)?;
            let op = rmw(get(i)?).ok_or_else(|| err("atomicrmw op"))?;
            (Op::AtomicRmw { op, ptr, val }, et)
        }
        46 | 37 => {
            let (ptr, pt) = r.value_type_pair(ops, &mut i)?;
            let (cmp, ct) = if rec.code == 46 {
                r.value_type_pair(ops, &mut i)?
            } else {
                let et =
                    r.m.pointee(pt)
                        .ok_or_else(|| err("cmpxchg on a non-pointer"))?;
                (r.pop_value(ops, &mut i, et)?, et)
            };
            let new = r.pop_value(ops, &mut i, ct)?;
            if ops.len() < i.saturating_add(3) || ops.len() > i.saturating_add(5) {
                return Err(err("cmpxchg record"));
            }
            let pair = ops.len() >= 8;
            let ty = if pair {
                let b1 = r.m.intern(Type::Int(1));
                r.m.intern(Type::Struct {
                    name: None,
                    packed: false,
                    elems: vec![ct, b1],
                })
            } else {
                ct
            };
            (
                Op::CmpXchg {
                    ptr,
                    cmp,
                    new,
                    pair,
                },
                ty,
            )
        }
        36 => (Op::Fence, void),
        c => return Err(err(format!("unsupported instruction record {c}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// fold_int on a shared DAG (v1 = v0 + v0, v2 = v1 + v1, ...) stops at its node budget
    /// instead of visiting 2^depth nodes (security review of d3d12-perf3).
    #[test]
    fn fold_int_is_bounded_on_shared_dags() {
        let mut m = Module {
            types: vec![Type::Int(32)],
            ..Module::default()
        };
        m.values = vec![Value {
            ty: 0,
            kind: ValueKind::Const(Const::Int(1)),
        }];
        let insts: Vec<Inst> = (0..40u32)
            .map(|i| Inst {
                result: Some(1 + i),
                ty: 0,
                op: Op::Binop {
                    op: BinOp::Add,
                    l: i,
                    r: i,
                    flags: 0,
                },
            })
            .collect();
        let body = Body {
            values: (0..40u32)
                .map(|i| Value {
                    ty: 0,
                    kind: ValueKind::Inst(0, i),
                })
                .collect(),
            blocks: vec![BasicBlock { insts }],
        };
        // v3 = 8: a small chain folds
        assert_eq!(fold_int(&m, Some(&body), 3), Some(8));
        let t = std::time::Instant::now();
        assert_eq!(fold_int(&m, Some(&body), 40), None);
        assert!(t.elapsed() < std::time::Duration::from_millis(50));
    }

    /// fold_int: DXC's constant offset chains fold at the instructions' widths; shifts by the
    /// width or more (poison), divisions and non-constant operands do not.
    #[test]
    fn fold_int_folds_constant_chains_at_their_width() {
        // types: 0 = i32, 1 = i8, 2 = i64
        let i32t = 0;
        let mut m = Module {
            types: vec![Type::Int(32), Type::Int(8), Type::Int(64)],
            ..Module::default()
        };
        let c = |ty, x| Value {
            ty,
            kind: ValueKind::Const(Const::Int(x)),
        };
        // module values: 0 = 128, 1 = 0, 2 = 4, 3 = -1 (i32), 4 = 200 as i8 (-56), 5 = 32
        m.values = vec![
            c(i32t, 128),
            c(i32t, 0),
            c(i32t, 4),
            c(i32t, -1),
            c(1, -56),
            c(i32t, 32),
        ];
        let n = m.values.len() as u32;
        let ops = vec![
            // n+0 = 128 + 0; n+1 = (n+0) >> 4 = 8
            (
                i32t,
                Op::Binop {
                    op: BinOp::Add,
                    l: 0,
                    r: 1,
                    flags: 0,
                },
            ),
            (
                i32t,
                Op::Binop {
                    op: BinOp::LShr,
                    l: n,
                    r: 2,
                    flags: 0,
                },
            ),
            // n+2 = -1 >> 4 (logical, i32) = 0x0FFFFFFF
            (
                i32t,
                Op::Binop {
                    op: BinOp::LShr,
                    l: 3,
                    r: 2,
                    flags: 0,
                },
            ),
            // n+3 = zext i8 -56 (200) to i32 = 200; n+4 = sext = -56
            (
                i32t,
                Op::Cast {
                    op: CastOp::ZExt,
                    val: 4,
                },
            ),
            (
                i32t,
                Op::Cast {
                    op: CastOp::SExt,
                    val: 4,
                },
            ),
            // n+5 = -1 << 32: poison, not folded; n+6 = -1 * -1 = 1
            (
                i32t,
                Op::Binop {
                    op: BinOp::Shl,
                    l: 3,
                    r: 5,
                    flags: 0,
                },
            ),
            (
                i32t,
                Op::Binop {
                    op: BinOp::Mul,
                    l: 3,
                    r: 3,
                    flags: 0,
                },
            ),
            // n+7 = 0x7fffffff + 1 wraps to i32::MIN; n+8 = 128 / 4 not folded
            (
                i32t,
                Op::Binop {
                    op: BinOp::Add,
                    l: n + 9,
                    r: n + 6,
                    flags: 0,
                },
            ),
            (
                i32t,
                Op::Binop {
                    op: BinOp::UDiv,
                    l: 0,
                    r: 2,
                    flags: 0,
                },
            ),
            // n+9 = 0x7fffffff (lshr -1 by 1 via n+2? no: -1 lshr 1)
            (
                i32t,
                Op::Binop {
                    op: BinOp::LShr,
                    l: 3,
                    r: n + 6,
                    flags: 0,
                },
            ),
            // n+10 = 8 + an argument: not folded
            (
                i32t,
                Op::Binop {
                    op: BinOp::Add,
                    l: n + 1,
                    r: n + 11,
                    flags: 0,
                },
            ),
        ];
        let mut values: Vec<Value> = (0..ops.len() as u32)
            .map(|i| Value {
                ty: ops[i as usize].0,
                kind: ValueKind::Inst(0, i),
            })
            .collect();
        values.push(Value {
            ty: i32t,
            kind: ValueKind::Arg(0),
        });
        let body = Body {
            blocks: vec![BasicBlock {
                insts: ops
                    .into_iter()
                    .enumerate()
                    .map(|(i, (ty, op))| Inst {
                        result: Some(n + i as u32),
                        ty,
                        op,
                    })
                    .collect(),
            }],
            values,
        };
        let f = |v| fold_int(&m, Some(&body), v);
        assert_eq!(f(n), Some(128));
        assert_eq!(f(n + 1), Some(8));
        assert_eq!(f(n + 2), Some(0x0FFF_FFFF));
        assert_eq!(f(n + 3), Some(200));
        assert_eq!(f(n + 4), Some(-56));
        assert_eq!(f(n + 5), None);
        assert_eq!(f(n + 6), Some(1));
        assert_eq!(f(n + 9), Some(0x7FFF_FFFF));
        assert_eq!(f(n + 7), Some(i64::from(i32::MIN)));
        assert_eq!(f(n + 8), None);
        assert_eq!(f(n + 10), None);
    }

    /// is_fp walks vector element types iteratively: a table whose vector is its own
    /// element (the type parser refuses those, but Module is public) does not recurse.
    #[test]
    fn is_fp_on_a_self_referencing_vector_terminates() {
        let m = Module {
            types: vec![
                Type::Vector { len: 2, elem: 0 },
                Type::Vector { len: 2, elem: 2 },
                Type::Float,
            ],
            ..Module::default()
        };
        assert!(!m.is_fp(0));
        assert!(m.is_fp(1));
    }

    #[test]
    fn signed_vbr() {
        assert_eq!(decode_signed(0), 0);
        assert_eq!(decode_signed(2), 1);
        assert_eq!(decode_signed(3), -1);
        assert_eq!(decode_signed(1), i64::MIN);
    }

    #[test]
    fn alignment() {
        assert_eq!(align_of(0).unwrap(), 0);
        assert_eq!(align_of(3).unwrap(), 4);
        assert!(align_of(40).is_err());
    }
}
