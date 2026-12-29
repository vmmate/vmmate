//! A typed-pointer LLVM IR model, the subset AIR kernels need, built with a non-panicking
//! builder. Misuse (an ill-typed operand, a block without a terminator) is recorded in the
//! module's error list; the writers refuse a module with errors, so a translator bug becomes a
//! per-shader fallback to MSL instead of a crash.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConstId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FuncId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MdId(pub u32);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    Void,
    Half,
    Float,
    Double,
    Label,
    Metadata,
    Int(u32),
    Ptr {
        pointee: TypeId,
        addrspace: u32,
    },
    Vector {
        len: u32,
        elem: TypeId,
    },
    Array {
        len: u64,
        elem: TypeId,
    },
    Struct {
        name: Option<String>,
        packed: bool,
        elems: Vec<TypeId>,
    },
    Function {
        ret: TypeId,
        params: Vec<TypeId>,
        vararg: bool,
    },
    /// A named struct without a body (%struct._texture_2d_t = type opaque): AIR's texture and
    /// sampler handles, used only behind pointers.
    Opaque(String),
}

/// A value an instruction can use. Arg and Inst are local to the function being built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Value {
    Const(ConstId),
    Global(GlobalId),
    Func(FuncId),
    Arg(u32),
    Inst(InstId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Const {
    /// The low "width" bits of an integer.
    Int {
        ty: TypeId,
        bits: u64,
    },
    /// IEEE bits of a half, float or double.
    Float {
        ty: TypeId,
        bits: u64,
    },
    /// null pointer or zeroinitializer.
    Null(TypeId),
    Undef(TypeId),
    Poison(TypeId),
    /// Vector, array or struct of constants.
    Aggregate {
        ty: TypeId,
        elems: Vec<ConstId>,
    },
}

impl Const {
    pub fn ty(&self) -> TypeId {
        match self {
            Const::Int { ty, .. }
            | Const::Float { ty, .. }
            | Const::Null(ty)
            | Const::Undef(ty)
            | Const::Poison(ty)
            | Const::Aggregate { ty, .. } => *ty,
        }
    }
}

/// Linkage, with LLVM's bitcode encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Linkage {
    External,
    Internal,
    Private,
    LinkOnceOdr,
}

impl Linkage {
    pub fn code(self) -> u64 {
        match self {
            Linkage::External => 0,
            Linkage::Internal => 3,
            Linkage::Private => 9,
            Linkage::LinkOnceOdr => 19,
        }
    }

    pub fn keyword(self) -> &'static str {
        match self {
            Linkage::External => "",
            Linkage::Internal => "internal ",
            Linkage::Private => "private ",
            Linkage::LinkOnceOdr => "linkonce_odr ",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Global {
    pub name: String,
    /// The value type (not the pointer type).
    pub ty: TypeId,
    pub addrspace: u32,
    pub constant: bool,
    pub init: Option<ConstId>,
    pub linkage: Linkage,
    pub align: Option<u32>,
    pub unnamed_addr: bool,
}

/// Enum attributes, with LLVM's bitcode attribute kind numbers (ATTR_KIND_*).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EnumAttr {
    AlwaysInline,
    NoAlias,
    NoCapture,
    NoInline,
    NoReturn,
    NoUnwind,
    ReadNone,
    ReadOnly,
    NonNull,
    Convergent,
    ArgMemOnly,
    NoRecurse,
    InaccessibleMemOnly,
    WriteOnly,
    Speculatable,
    ImmArg,
    WillReturn,
    NoFree,
    NoSync,
    NoUndef,
    MustProgress,
}

impl EnumAttr {
    pub fn code(self) -> u64 {
        match self {
            EnumAttr::AlwaysInline => 2,
            EnumAttr::NoAlias => 9,
            EnumAttr::NoCapture => 11,
            EnumAttr::NoInline => 14,
            EnumAttr::NoReturn => 17,
            EnumAttr::NoUnwind => 18,
            EnumAttr::ReadNone => 20,
            EnumAttr::ReadOnly => 21,
            EnumAttr::NonNull => 39,
            EnumAttr::Convergent => 43,
            EnumAttr::ArgMemOnly => 45,
            EnumAttr::NoRecurse => 48,
            EnumAttr::InaccessibleMemOnly => 49,
            EnumAttr::WriteOnly => 52,
            EnumAttr::Speculatable => 53,
            EnumAttr::ImmArg => 60,
            EnumAttr::WillReturn => 61,
            EnumAttr::NoFree => 62,
            EnumAttr::NoSync => 63,
            EnumAttr::NoUndef => 68,
            EnumAttr::MustProgress => 70,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            EnumAttr::AlwaysInline => "alwaysinline",
            EnumAttr::NoAlias => "noalias",
            EnumAttr::NoCapture => "nocapture",
            EnumAttr::NoInline => "noinline",
            EnumAttr::NoReturn => "noreturn",
            EnumAttr::NoUnwind => "nounwind",
            EnumAttr::ReadNone => "readnone",
            EnumAttr::ReadOnly => "readonly",
            EnumAttr::NonNull => "nonnull",
            EnumAttr::Convergent => "convergent",
            EnumAttr::ArgMemOnly => "argmemonly",
            EnumAttr::NoRecurse => "norecurse",
            EnumAttr::InaccessibleMemOnly => "inaccessiblememonly",
            EnumAttr::WriteOnly => "writeonly",
            EnumAttr::Speculatable => "speculatable",
            EnumAttr::ImmArg => "immarg",
            EnumAttr::WillReturn => "willreturn",
            EnumAttr::NoFree => "nofree",
            EnumAttr::NoSync => "nosync",
            EnumAttr::NoUndef => "noundef",
            EnumAttr::MustProgress => "mustprogress",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IntAttr {
    Align,
    Dereferenceable,
    DereferenceableOrNull,
}

impl IntAttr {
    pub fn code(self) -> u64 {
        match self {
            IntAttr::Align => 1,
            IntAttr::Dereferenceable => 41,
            IntAttr::DereferenceableOrNull => 42,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Attr {
    Enum(EnumAttr),
    Int(IntAttr, u64),
    /// A string attribute; an empty value prints as the key alone.
    Str(String, String),
}

/// A sorted, duplicate-free attribute set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AttrSet(Vec<Attr>);

impl AttrSet {
    pub fn new(mut attrs: Vec<Attr>) -> Self {
        attrs.sort();
        attrs.dedup();
        AttrSet(attrs)
    }

    pub fn of(attrs: &[EnumAttr]) -> Self {
        Self::new(attrs.iter().map(|&a| Attr::Enum(a)).collect())
    }

    pub fn attrs(&self) -> &[Attr] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Function, return and parameter attributes of a function or call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AttrList {
    pub func: AttrSet,
    pub ret: AttrSet,
    pub params: Vec<AttrSet>,
}

impl AttrList {
    pub fn func(attrs: &[EnumAttr]) -> Self {
        AttrList {
            func: AttrSet::of(attrs),
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.func.is_empty() && self.ret.is_empty() && self.params.iter().all(AttrSet::is_empty)
    }

    /// The same list without trailing empty parameter sets.
    pub fn normalized(&self) -> AttrList {
        let mut out = self.clone();
        while out.params.last().is_some_and(AttrSet::is_empty) {
            out.params.pop();
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

impl BinOp {
    pub fn code(self) -> u64 {
        match self {
            BinOp::Add | BinOp::FAdd => 0,
            BinOp::Sub | BinOp::FSub => 1,
            BinOp::Mul | BinOp::FMul => 2,
            BinOp::UDiv => 3,
            BinOp::SDiv | BinOp::FDiv => 4,
            BinOp::URem => 5,
            BinOp::SRem | BinOp::FRem => 6,
            BinOp::Shl => 7,
            BinOp::LShr => 8,
            BinOp::AShr => 9,
            BinOp::And => 10,
            BinOp::Or => 11,
            BinOp::Xor => 12,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            BinOp::Add => "add",
            BinOp::Sub => "sub",
            BinOp::Mul => "mul",
            BinOp::UDiv => "udiv",
            BinOp::SDiv => "sdiv",
            BinOp::URem => "urem",
            BinOp::SRem => "srem",
            BinOp::Shl => "shl",
            BinOp::LShr => "lshr",
            BinOp::AShr => "ashr",
            BinOp::And => "and",
            BinOp::Or => "or",
            BinOp::Xor => "xor",
            BinOp::FAdd => "fadd",
            BinOp::FSub => "fsub",
            BinOp::FMul => "fmul",
            BinOp::FDiv => "fdiv",
            BinOp::FRem => "frem",
        }
    }

    pub fn is_float(self) -> bool {
        matches!(
            self,
            BinOp::FAdd | BinOp::FSub | BinOp::FMul | BinOp::FDiv | BinOp::FRem
        )
    }

    /// Takes nuw/nsw.
    pub fn wraps(self) -> bool {
        matches!(self, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Shl)
    }

    /// Takes exact.
    pub fn exact(self) -> bool {
        matches!(self, BinOp::UDiv | BinOp::SDiv | BinOp::LShr | BinOp::AShr)
    }
}

/// Integer flags in their bitcode bits.
pub const NUW: u8 = 1;
pub const NSW: u8 = 2;
pub const EXACT: u8 = 1;

/// Fast-math flags, in their bitcode bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FastMath(pub u8);

impl FastMath {
    pub const NONE: FastMath = FastMath(0);
    pub const NNAN: u8 = 1 << 1;
    pub const NINF: u8 = 1 << 2;
    pub const NSZ: u8 = 1 << 3;
    pub const ARCP: u8 = 1 << 4;
    pub const CONTRACT: u8 = 1 << 5;
    pub const AFN: u8 = 1 << 6;
    pub const REASSOC: u8 = 1 << 7;
    /// Every flag: LLVM prints this as "fast".
    pub const FAST: FastMath = FastMath(0xfe);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    BitCast,
    AddrSpaceCast,
}

impl CastOp {
    pub fn code(self) -> u64 {
        self as u64
    }

    pub fn name(self) -> &'static str {
        match self {
            CastOp::Trunc => "trunc",
            CastOp::ZExt => "zext",
            CastOp::SExt => "sext",
            CastOp::FpToUi => "fptoui",
            CastOp::FpToSi => "fptosi",
            CastOp::UiToFp => "uitofp",
            CastOp::SiToFp => "sitofp",
            CastOp::FpTrunc => "fptrunc",
            CastOp::FpExt => "fpext",
            CastOp::PtrToInt => "ptrtoint",
            CastOp::IntToPtr => "inttoptr",
            CastOp::BitCast => "bitcast",
            CastOp::AddrSpaceCast => "addrspacecast",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntPred {
    Eq,
    Ne,
    Ugt,
    Uge,
    Ult,
    Ule,
    Sgt,
    Sge,
    Slt,
    Sle,
}

impl IntPred {
    pub fn code(self) -> u64 {
        32 + self as u64
    }

    pub fn name(self) -> &'static str {
        [
            "eq", "ne", "ugt", "uge", "ult", "ule", "sgt", "sge", "slt", "sle",
        ][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatPred {
    False,
    Oeq,
    Ogt,
    Oge,
    Olt,
    Ole,
    One,
    Ord,
    Uno,
    Ueq,
    Ugt,
    Uge,
    Ult,
    Ule,
    Une,
    True,
}

impl FloatPred {
    pub fn code(self) -> u64 {
        self as u64
    }

    pub fn name(self) -> &'static str {
        [
            "false", "oeq", "ogt", "oge", "olt", "ole", "one", "ord", "uno", "ueq", "ugt", "uge",
            "ult", "ule", "une", "true",
        ][self as usize]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inst {
    Bin {
        op: BinOp,
        lhs: Value,
        rhs: Value,
        flags: u8,
    },
    FNeg {
        val: Value,
        fmf: FastMath,
    },
    Cast {
        op: CastOp,
        val: Value,
        to: TypeId,
    },
    ICmp {
        pred: IntPred,
        lhs: Value,
        rhs: Value,
    },
    FCmp {
        pred: FloatPred,
        lhs: Value,
        rhs: Value,
        fmf: FastMath,
    },
    Select {
        cond: Value,
        t: Value,
        f: Value,
    },
    Phi {
        incoming: Vec<(Value, BlockId)>,
    },
    Alloca {
        ty: TypeId,
        count: Value,
        align: u32,
    },
    Load {
        ptr: Value,
        align: u32,
        volatile: bool,
    },
    Store {
        val: Value,
        ptr: Value,
        align: u32,
        volatile: bool,
    },
    Gep {
        inbounds: bool,
        source: TypeId,
        base: Value,
        indices: Vec<Value>,
    },
    Call {
        callee: FuncId,
        args: Vec<Value>,
        attrs: AttrList,
        fmf: FastMath,
        tail: bool,
    },
    ExtractElement {
        vec: Value,
        idx: Value,
    },
    InsertElement {
        vec: Value,
        val: Value,
        idx: Value,
    },
    ShuffleVector {
        a: Value,
        b: Value,
        mask: ConstId,
    },
    ExtractValue {
        agg: Value,
        idx: Vec<u32>,
    },
    InsertValue {
        agg: Value,
        val: Value,
        idx: Vec<u32>,
    },
    Br(BlockId),
    CondBr {
        cond: Value,
        t: BlockId,
        f: BlockId,
    },
    Switch {
        cond: Value,
        default: BlockId,
        cases: Vec<(ConstId, BlockId)>,
    },
    Ret(Option<Value>),
    Unreachable,
}

impl Inst {
    pub fn is_terminator(&self) -> bool {
        matches!(
            self,
            Inst::Br(_)
                | Inst::CondBr { .. }
                | Inst::Switch { .. }
                | Inst::Ret(_)
                | Inst::Unreachable
        )
    }

    /// Every value operand, in operand order.
    pub fn operands(&self) -> Vec<Value> {
        match self {
            Inst::Bin { lhs, rhs, .. }
            | Inst::ICmp { lhs, rhs, .. }
            | Inst::FCmp { lhs, rhs, .. } => {
                vec![*lhs, *rhs]
            }
            Inst::FNeg { val, .. } | Inst::Cast { val, .. } => vec![*val],
            Inst::Select { cond, t, f } => vec![*cond, *t, *f],
            Inst::Phi { incoming } => incoming.iter().map(|(v, _)| *v).collect(),
            Inst::Alloca { count, .. } => vec![*count],
            Inst::Br(_) | Inst::Unreachable => vec![],
            Inst::Load { ptr, .. } => vec![*ptr],
            Inst::Store { val, ptr, .. } => vec![*val, *ptr],
            Inst::Gep { base, indices, .. } => {
                let mut v = vec![*base];
                v.extend(indices.iter().copied());
                v
            }
            Inst::Call { callee, args, .. } => {
                let mut v = vec![Value::Func(*callee)];
                v.extend(args.iter().copied());
                v
            }
            Inst::ExtractElement { vec, idx } => vec![*vec, *idx],
            Inst::InsertElement { vec, val, idx } => vec![*vec, *val, *idx],
            Inst::ShuffleVector { a, b, mask } => vec![*a, *b, Value::Const(*mask)],
            Inst::ExtractValue { agg, .. } => vec![*agg],
            Inst::InsertValue { agg, val, .. } => vec![*agg, *val],
            Inst::CondBr { cond, .. } => vec![*cond],
            Inst::Switch { cond, cases, .. } => {
                let mut v = vec![*cond];
                v.extend(cases.iter().map(|(c, _)| Value::Const(*c)));
                v
            }
            Inst::Ret(v) => v.iter().copied().collect(),
        }
    }

    /// Visit every replaceable value operand mutably: the operands() list without the callee
    /// and the constant-only operands (switch cases, shuffle masks).
    pub fn for_each_operand_mut(&mut self, mut f: impl FnMut(&mut Value)) {
        match self {
            Inst::Bin { lhs, rhs, .. }
            | Inst::ICmp { lhs, rhs, .. }
            | Inst::FCmp { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Inst::FNeg { val, .. } | Inst::Cast { val, .. } => f(val),
            Inst::Select { cond, t, f: e } => {
                f(cond);
                f(t);
                f(e);
            }
            Inst::Phi { incoming } => incoming.iter_mut().for_each(|(v, _)| f(v)),
            Inst::Alloca { count, .. } => f(count),
            Inst::Load { ptr, .. } => f(ptr),
            Inst::Store { val, ptr, .. } => {
                f(val);
                f(ptr);
            }
            Inst::Gep { base, indices, .. } => {
                f(base);
                indices.iter_mut().for_each(f);
            }
            Inst::Call { args, .. } => args.iter_mut().for_each(f),
            Inst::ExtractElement { vec, idx } => {
                f(vec);
                f(idx);
            }
            Inst::InsertElement { vec, val, idx } => {
                f(vec);
                f(val);
                f(idx);
            }
            Inst::ShuffleVector { a, b, .. } => {
                f(a);
                f(b);
            }
            Inst::ExtractValue { agg, .. } => f(agg),
            Inst::InsertValue { agg, val, .. } => {
                f(agg);
                f(val);
            }
            Inst::CondBr { cond, .. } | Inst::Switch { cond, .. } => f(cond),
            Inst::Ret(Some(v)) => f(v),
            Inst::Ret(None) | Inst::Br(_) | Inst::Unreachable => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstData {
    pub inst: Inst,
    /// Result type (void for none).
    pub ty: TypeId,
    pub name: Option<String>,
    /// Metadata attachments: (kind index into Module::md_kinds, node).
    pub md: Vec<(u32, MdId)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Block {
    pub name: Option<String>,
    pub insts: Vec<InstId>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Body {
    pub blocks: Vec<Block>,
    pub insts: Vec<InstData>,
    pub arg_names: Vec<Option<String>>,
    used_names: HashMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    /// The function type.
    pub ty: TypeId,
    pub linkage: Linkage,
    pub attrs: AttrList,
    pub body: Option<Body>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Md {
    String(Vec<u8>),
    /// A module-level value (constant, global or function).
    Value(Value),
    Node {
        ops: Vec<Option<MdId>>,
        distinct: bool,
        serial: u32,
    },
}

/// Cap on the expanded size of one anonymous type, so a chain like {t, t} cannot make the .ll
/// printer or a layout walk exponential.
pub const MAX_TYPE_WEIGHT: u64 = 1 << 16;

/// Cap on how deeply one type nests (a named struct counts as depth 1 where it is referenced), so
/// the recursive .ll printer stays within a small thread stack whatever a translated shader asks
/// for.
pub const MAX_TYPE_DEPTH: u32 = 256;

/// A module: types, constants and metadata are interned, so equal requests share an ID.
#[derive(Debug, Clone)]
pub struct Module {
    pub source_filename: String,
    pub triple: String,
    pub datalayout: String,
    pub types: Vec<Type>,
    type_ids: HashMap<Type, TypeId>,
    /// Types an anonymous type expands to when printed (named structs count as one).
    type_weight: Vec<u64>,
    /// Nesting depth of each type (see MAX_TYPE_DEPTH).
    type_depth: Vec<u32>,
    pub consts: Vec<Const>,
    const_ids: HashMap<Const, ConstId>,
    pub globals: Vec<Global>,
    pub functions: Vec<Function>,
    pub md: Vec<Md>,
    md_ids: HashMap<Md, MdId>,
    pub named_md: Vec<(String, Vec<MdId>)>,
    pub md_kinds: Vec<String>,
    pub errors: Vec<String>,
    distinct_serial: u32,
}

impl Module {
    pub fn new(source_filename: &str, triple: &str, datalayout: &str) -> Self {
        Module {
            source_filename: source_filename.to_string(),
            triple: triple.to_string(),
            datalayout: datalayout.to_string(),
            types: Vec::new(),
            type_ids: HashMap::new(),
            type_weight: Vec::new(),
            type_depth: Vec::new(),
            consts: Vec::new(),
            const_ids: HashMap::new(),
            globals: Vec::new(),
            functions: Vec::new(),
            md: Vec::new(),
            md_ids: HashMap::new(),
            named_md: Vec::new(),
            md_kinds: Vec::new(),
            errors: Vec::new(),
            distinct_serial: 0,
        }
    }

    pub fn error(&mut self, msg: impl Into<String>) {
        self.errors.push(msg.into());
    }

    // ---- types ----

    pub fn ty(&mut self, t: Type) -> TypeId {
        if let Some(&id) = self.type_ids.get(&t) {
            return id;
        }
        let refs: Vec<TypeId> = match &t {
            Type::Ptr { pointee, .. } => vec![*pointee],
            Type::Vector { elem, .. } | Type::Array { elem, .. } => vec![*elem],
            Type::Struct { elems, .. } => elems.clone(),
            Type::Function { ret, params, .. } => std::iter::once(*ret)
                .chain(params.iter().copied())
                .collect(),
            _ => Vec::new(),
        };
        if refs.iter().any(|r| r.0 as usize >= self.types.len()) {
            self.error("a type names a type that does not exist yet");
            return self.int(32);
        }
        let weight = match &t {
            Type::Struct { name: Some(_), .. } => 1,
            _ => refs.iter().fold(1u64, |w, r| {
                w.saturating_add(self.type_weight[r.0 as usize])
            }),
        };
        if weight > MAX_TYPE_WEIGHT {
            self.error("an anonymous type nests too many types");
            return self.int(32);
        }
        let depth = match &t {
            Type::Struct { name: Some(_), .. } => 1,
            _ => refs
                .iter()
                .map(|r| self.type_depth[r.0 as usize])
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        };
        if depth > MAX_TYPE_DEPTH {
            self.error("a type nests too deeply");
            return self.int(32);
        }
        let id = TypeId(self.types.len() as u32);
        self.types.push(t.clone());
        self.type_weight.push(weight);
        self.type_depth.push(depth);
        self.type_ids.insert(t, id);
        id
    }

    pub fn type_of(&self, t: TypeId) -> &Type {
        self.types.get(t.0 as usize).unwrap_or(&Type::Void)
    }

    pub fn void(&mut self) -> TypeId {
        self.ty(Type::Void)
    }
    pub fn int(&mut self, width: u32) -> TypeId {
        self.ty(Type::Int(width))
    }
    pub fn i1(&mut self) -> TypeId {
        self.int(1)
    }
    pub fn i8(&mut self) -> TypeId {
        self.int(8)
    }
    pub fn i16(&mut self) -> TypeId {
        self.int(16)
    }
    pub fn i32(&mut self) -> TypeId {
        self.int(32)
    }
    pub fn i64(&mut self) -> TypeId {
        self.int(64)
    }
    pub fn half(&mut self) -> TypeId {
        self.ty(Type::Half)
    }
    pub fn float(&mut self) -> TypeId {
        self.ty(Type::Float)
    }
    pub fn double(&mut self) -> TypeId {
        self.ty(Type::Double)
    }
    pub fn label(&mut self) -> TypeId {
        self.ty(Type::Label)
    }
    pub fn metadata_type(&mut self) -> TypeId {
        self.ty(Type::Metadata)
    }
    pub fn ptr(&mut self, pointee: TypeId, addrspace: u32) -> TypeId {
        self.ty(Type::Ptr { pointee, addrspace })
    }
    pub fn vector(&mut self, len: u32, elem: TypeId) -> TypeId {
        self.ty(Type::Vector { len, elem })
    }
    pub fn array(&mut self, len: u64, elem: TypeId) -> TypeId {
        self.ty(Type::Array { len, elem })
    }
    pub fn struct_type(&mut self, elems: Vec<TypeId>, packed: bool) -> TypeId {
        self.ty(Type::Struct {
            name: None,
            packed,
            elems,
        })
    }

    /// A named struct. A name may carry only one body: a second body for the same name is an
    /// error.
    pub fn named_struct(&mut self, name: &str, elems: Vec<TypeId>, packed: bool) -> TypeId {
        let clash = self.types.iter().any(|t| match t {
            Type::Struct {
                name: Some(n),
                packed: p,
                elems: e,
            } => n == name && (*p != packed || *e != elems),
            Type::Opaque(n) => n == name,
            _ => false,
        });
        if clash {
            self.error(format!(
                "struct %{name} defined twice with different bodies"
            ));
        }
        self.ty(Type::Struct {
            name: Some(name.to_string()),
            packed,
            elems,
        })
    }

    /// An opaque named struct. A name is either opaque or has a body, never both.
    pub fn opaque(&mut self, name: &str) -> TypeId {
        let clash = self
            .types
            .iter()
            .any(|t| matches!(t, Type::Struct { name: Some(n), .. } if n == name));
        if clash {
            self.error(format!("struct %{name} is both opaque and defined"));
        }
        self.ty(Type::Opaque(name.to_string()))
    }

    pub fn function_type(&mut self, ret: TypeId, params: Vec<TypeId>, vararg: bool) -> TypeId {
        self.ty(Type::Function {
            ret,
            params,
            vararg,
        })
    }

    pub fn is_void(&self, t: TypeId) -> bool {
        matches!(self.type_of(t), Type::Void)
    }

    pub fn pointee(&self, t: TypeId) -> Option<(TypeId, u32)> {
        match self.type_of(t) {
            Type::Ptr { pointee, addrspace } => Some((*pointee, *addrspace)),
            _ => None,
        }
    }

    /// Element type of a vector, array or pointer, scalar type of a scalar.
    pub fn scalar_of(&self, t: TypeId) -> TypeId {
        match self.type_of(t) {
            Type::Vector { elem, .. } => *elem,
            _ => t,
        }
    }

    pub fn is_int(&self, t: TypeId) -> bool {
        matches!(self.type_of(self.scalar_of(t)), Type::Int(_))
    }

    pub fn is_fp(&self, t: TypeId) -> bool {
        matches!(
            self.type_of(self.scalar_of(t)),
            Type::Half | Type::Float | Type::Double
        )
    }

    pub fn is_first_class(&self, t: TypeId) -> bool {
        !matches!(
            self.type_of(t),
            Type::Void | Type::Function { .. } | Type::Label | Type::Metadata | Type::Opaque(_)
        )
    }

    // ---- constants ----

    pub fn konst(&mut self, c: Const) -> Value {
        if let Some(&id) = self.const_ids.get(&c) {
            return Value::Const(id);
        }
        let id = ConstId(self.consts.len() as u32);
        self.consts.push(c.clone());
        self.const_ids.insert(c, id);
        Value::Const(id)
    }

    pub fn const_id(&mut self, c: Const) -> ConstId {
        match self.konst(c) {
            Value::Const(id) => id,
            _ => ConstId(0),
        }
    }

    /// An integer constant of type ty (an integer type of up to 64 bits).
    pub fn const_int(&mut self, ty: TypeId, v: i64) -> Value {
        let Type::Int(w) = *self.type_of(ty) else {
            self.error("const_int of a non-integer type");
            return self.konst(Const::Undef(ty));
        };
        if w == 0 || w > 64 {
            self.error(format!("integer constants of i{w} are not supported"));
            return self.konst(Const::Undef(ty));
        }
        let bits = if w == 64 {
            v as u64
        } else {
            (v as u64) & ((1u64 << w) - 1)
        };
        self.konst(Const::Int { ty, bits })
    }

    pub fn const_i32(&mut self, v: i32) -> Value {
        let t = self.i32();
        self.const_int(t, i64::from(v))
    }

    pub fn const_u32(&mut self, v: u32) -> Value {
        let t = self.i32();
        self.const_int(t, i64::from(v))
    }

    pub fn const_i64(&mut self, v: i64) -> Value {
        let t = self.i64();
        self.const_int(t, v)
    }

    pub fn const_bool(&mut self, v: bool) -> Value {
        let t = self.i1();
        self.const_int(t, i64::from(v))
    }

    pub fn const_f32(&mut self, v: f32) -> Value {
        let ty = self.float();
        self.konst(Const::Float {
            ty,
            bits: u64::from(v.to_bits()),
        })
    }

    pub fn const_f64(&mut self, v: f64) -> Value {
        let ty = self.double();
        self.konst(Const::Float {
            ty,
            bits: v.to_bits(),
        })
    }

    pub fn const_f16_bits(&mut self, bits: u16) -> Value {
        let ty = self.half();
        self.konst(Const::Float {
            ty,
            bits: u64::from(bits),
        })
    }

    pub fn const_null(&mut self, ty: TypeId) -> Value {
        self.konst(Const::Null(ty))
    }

    pub fn undef(&mut self, ty: TypeId) -> Value {
        self.konst(Const::Undef(ty))
    }

    pub fn poison(&mut self, ty: TypeId) -> Value {
        self.konst(Const::Poison(ty))
    }

    /// A vector, array or struct constant; every element must be a constant of the right type.
    pub fn const_aggregate(&mut self, ty: TypeId, elems: &[Value]) -> Value {
        let (count, uniform, fields) = match self.type_of(ty) {
            Type::Vector { len, elem } => (u64::from(*len), Some(*elem), Vec::new()),
            Type::Array { len, elem } => (*len, Some(*elem), Vec::new()),
            Type::Struct { elems, .. } => (elems.len() as u64, None, elems.clone()),
            _ => {
                self.error("const_aggregate of a non-aggregate type");
                return self.konst(Const::Undef(ty));
            }
        };
        if count != elems.len() as u64 {
            self.error("const_aggregate: wrong element count");
            return self.konst(Const::Undef(ty));
        }
        let mut ids = Vec::with_capacity(elems.len());
        for (k, v) in elems.iter().enumerate() {
            let w = uniform.or_else(|| fields.get(k).copied());
            match *v {
                Value::Const(c) if self.consts.get(c.0 as usize).map(Const::ty) == w => ids.push(c),
                _ => {
                    self.error("const_aggregate: element is not a constant of the element type");
                    return self.konst(Const::Undef(ty));
                }
            }
        }
        self.konst(Const::Aggregate { ty, elems: ids })
    }

    /// A vector of i32 constants (shuffle masks, vector constants).
    pub fn const_vec_i32(&mut self, vals: &[i32]) -> Value {
        let i32t = self.i32();
        let ty = self.vector(vals.len() as u32, i32t);
        let elems: Vec<Value> = vals.iter().map(|&v| self.const_i32(v)).collect();
        self.const_aggregate(ty, &elems)
    }

    // ---- globals and functions ----

    pub fn add_global(&mut self, g: Global) -> Value {
        if let Some(c) = g.init
            && self.consts.get(c.0 as usize).map(Const::ty) != Some(g.ty)
        {
            self.error(format!("global @{}: initializer type differs", g.name));
        }
        if self.name_taken(&g.name) {
            self.error(format!("global @{} defined twice", g.name));
        }
        self.globals.push(g);
        Value::Global(GlobalId(self.globals.len() as u32 - 1))
    }

    fn name_taken(&self, name: &str) -> bool {
        self.globals.iter().any(|g| g.name == name) || self.functions.iter().any(|f| f.name == name)
    }

    pub fn find_function(&self, name: &str) -> Option<FuncId> {
        self.functions
            .iter()
            .position(|f| f.name == name)
            .map(|i| FuncId(i as u32))
    }

    /// Declare an external function, or return the existing one with that name (an existing one
    /// with another type is an error).
    pub fn declare(&mut self, name: &str, fnty: TypeId, attrs: AttrList) -> FuncId {
        if let Some(f) = self.find_function(name) {
            if self.functions[f.0 as usize].ty != fnty {
                self.error(format!("@{name} declared with two types"));
            }
            return f;
        }
        if self.globals.iter().any(|g| g.name == name) {
            self.error(format!("@{name} is a global variable"));
        }
        if !matches!(self.type_of(fnty), Type::Function { .. }) {
            self.error(format!("@{name}: not a function type"));
        }
        self.functions.push(Function {
            name: name.to_string(),
            ty: fnty,
            linkage: Linkage::External,
            attrs: attrs.normalized(),
            body: None,
        });
        FuncId(self.functions.len() as u32 - 1)
    }

    /// Define a function with an empty body; add blocks with a FunctionBuilder.
    pub fn define(
        &mut self,
        name: &str,
        fnty: TypeId,
        linkage: Linkage,
        attrs: AttrList,
    ) -> FuncId {
        if self.name_taken(name) {
            self.error(format!("@{name} defined twice"));
        }
        let nparams = match self.type_of(fnty) {
            Type::Function { params, .. } => params.len(),
            _ => {
                self.error(format!("@{name}: not a function type"));
                0
            }
        };
        self.functions.push(Function {
            name: name.to_string(),
            ty: fnty,
            linkage,
            attrs: attrs.normalized(),
            body: Some(Body {
                arg_names: vec![None; nparams],
                ..Default::default()
            }),
        });
        FuncId(self.functions.len() as u32 - 1)
    }

    pub fn fn_signature(&self, f: FuncId) -> Option<(TypeId, Vec<TypeId>, bool)> {
        let func = self.functions.get(f.0 as usize)?;
        match self.type_of(func.ty) {
            Type::Function {
                ret,
                params,
                vararg,
            } => Some((*ret, params.clone(), *vararg)),
            _ => None,
        }
    }

    pub fn builder(&mut self, f: FuncId) -> FunctionBuilder<'_> {
        FunctionBuilder {
            m: self,
            f,
            cur: None,
        }
    }

    /// The type of a value; local values (Arg, Inst) are looked up in function f.
    pub fn value_type(&mut self, f: Option<FuncId>, v: Value) -> TypeId {
        match v {
            Value::Const(c) => self
                .consts
                .get(c.0 as usize)
                .map(Const::ty)
                .unwrap_or(TypeId(0)),
            Value::Global(g) => {
                let (ty, a) = self
                    .globals
                    .get(g.0 as usize)
                    .map(|g| (g.ty, g.addrspace))
                    .unwrap_or((TypeId(0), 0));
                self.ptr(ty, a)
            }
            Value::Func(func) => {
                let ty = self
                    .functions
                    .get(func.0 as usize)
                    .map(|f| f.ty)
                    .unwrap_or(TypeId(0));
                self.ptr(ty, 0)
            }
            Value::Arg(i) => f
                .and_then(|f| self.fn_signature(f))
                .and_then(|(_, p, _)| p.get(i as usize).copied())
                .unwrap_or_else(|| self.void()),
            Value::Inst(i) => f
                .and_then(|f| self.functions.get(f.0 as usize))
                .and_then(|func| func.body.as_ref())
                .and_then(|b| b.insts.get(i.0 as usize))
                .map(|d| d.ty)
                .unwrap_or_else(|| self.void()),
        }
    }

    // ---- metadata ----

    fn md(&mut self, m: Md) -> MdId {
        if let Some(&id) = self.md_ids.get(&m) {
            return id;
        }
        let id = MdId(self.md.len() as u32);
        self.md.push(m.clone());
        self.md_ids.insert(m, id);
        id
    }

    pub fn md_string(&mut self, s: &str) -> MdId {
        self.md(Md::String(s.as_bytes().to_vec()))
    }

    /// Metadata wrapping a module-level value (a constant, global or function).
    pub fn md_value(&mut self, v: Value) -> MdId {
        if matches!(v, Value::Arg(_) | Value::Inst(_)) {
            self.error("function-local values in metadata are not supported");
        }
        if !self.module_value_exists(v) {
            self.error("md_value: the value does not exist in this module");
        }
        // the metadata VALUE record names the value's type, so intern pointer types now
        self.value_type(None, v);
        self.md(Md::Value(v))
    }

    pub fn md_i32(&mut self, v: i32) -> MdId {
        let c = self.const_i32(v);
        self.md_value(c)
    }

    /// A uniqued node: equal operand lists share an ID, as in LLVM.
    pub fn md_node(&mut self, ops: Vec<Option<MdId>>) -> MdId {
        self.md(Md::Node {
            ops,
            distinct: false,
            serial: 0,
        })
    }

    pub fn md_tuple(&mut self, ops: &[MdId]) -> MdId {
        self.md_node(ops.iter().map(|&m| Some(m)).collect())
    }

    pub fn md_distinct(&mut self, ops: Vec<Option<MdId>>) -> MdId {
        self.distinct_serial += 1;
        let serial = self.distinct_serial;
        self.md(Md::Node {
            ops,
            distinct: true,
            serial,
        })
    }

    /// A distinct node whose first operand is itself, then ops: the shape of alias scope and
    /// scope domain nodes (!0 = distinct !{!0, ...}).
    pub fn md_self_ref(&mut self, ops: &[MdId]) -> MdId {
        let id = MdId(self.md.len() as u32);
        let mut all = vec![Some(id)];
        all.extend(ops.iter().map(|&o| Some(o)));
        self.md_distinct(all)
    }

    /// Append a node to a named metadata list, creating the list on first use.
    pub fn add_named_md(&mut self, name: &str, node: MdId) {
        if !matches!(self.md.get(node.0 as usize), Some(Md::Node { .. })) {
            self.error(format!("!{name}: named metadata operands must be nodes"));
        }
        if let Some((_, list)) = self.named_md.iter_mut().find(|(n, _)| n == name) {
            list.push(node);
        } else {
            self.named_md.push((name.to_string(), vec![node]));
        }
    }

    pub fn md_kind(&mut self, name: &str) -> u32 {
        if let Some(i) = self.md_kinds.iter().position(|k| k == name) {
            return i as u32;
        }
        self.md_kinds.push(name.to_string());
        self.md_kinds.len() as u32 - 1
    }

    /// A module flag: !{i32 behaviour, !"key", value}.
    pub fn add_module_flag(&mut self, behaviour: u32, key: &str, value: Value) {
        let b = self.md_i32(behaviour as i32);
        let k = self.md_string(key);
        let v = self.md_value(value);
        let node = self.md_tuple(&[b, k, v]);
        self.add_named_md("llvm.module.flags", node);
    }

    /// Structural checks every writer runs first. Returns every problem found.
    fn module_value_exists(&self, v: Value) -> bool {
        match v {
            Value::Const(c) => (c.0 as usize) < self.consts.len(),
            Value::Global(g) => (g.0 as usize) < self.globals.len(),
            Value::Func(f) => (f.0 as usize) < self.functions.len(),
            Value::Arg(_) | Value::Inst(_) => false,
        }
    }

    pub fn verify(&self) -> Result<(), Vec<String>> {
        let mut errs = self.errors.clone();
        for (k, md) in self.md.iter().enumerate() {
            let ok = match md {
                Md::String(_) => true,
                Md::Value(v) => self.module_value_exists(*v),
                Md::Node { ops, .. } => {
                    ops.iter().flatten().all(|o| (o.0 as usize) < self.md.len())
                }
            };
            if !ok {
                errs.push(format!(
                    "!{k}: metadata names a value or node that does not exist"
                ));
            }
        }
        for g in &self.globals {
            if g.init
                .is_some_and(|c| self.consts.get(c.0 as usize).map(Const::ty) != Some(g.ty))
            {
                errs.push(format!(
                    "@{}: initializer missing or of another type",
                    g.name
                ));
            }
        }
        for f in &self.functions {
            let Some(body) = &f.body else { continue };
            let nparams = match self.type_of(f.ty) {
                Type::Function { params, .. } => params.len(),
                _ => usize::MAX,
            };
            if body.arg_names.len() != nparams {
                errs.push(format!(
                    "@{}: argument names do not match the signature",
                    f.name
                ));
            }
            if body.blocks.is_empty() {
                errs.push(format!("@{}: a definition without blocks", f.name));
            }
            for (bi, b) in body.blocks.iter().enumerate() {
                let n = b.insts.len();
                for (k, &i) in b.insts.iter().enumerate() {
                    let Some(d) = body.insts.get(i.0 as usize) else {
                        errs.push(format!("@{}: block {bi}: bad instruction id", f.name));
                        continue;
                    };
                    let phi = matches!(d.inst, Inst::Phi { .. });
                    if phi
                        && k > 0
                        && b.insts
                            .get(k - 1)
                            .and_then(|p| body.insts.get(p.0 as usize))
                            .is_some_and(|p| !matches!(p.inst, Inst::Phi { .. }))
                    {
                        errs.push(format!(
                            "@{}: block {bi}: phi after a non-phi instruction",
                            f.name
                        ));
                    }
                    if d.inst.is_terminator() != (k + 1 == n) {
                        errs.push(format!(
                            "@{}: block {bi}: a terminator must end the block, and only there",
                            f.name
                        ));
                    }
                    let targets: Vec<BlockId> = match &d.inst {
                        Inst::Br(t) => vec![*t],
                        Inst::CondBr { t, f, .. } => vec![*t, *f],
                        Inst::Switch { default, cases, .. } => {
                            let mut v = vec![*default];
                            v.extend(cases.iter().map(|c| c.1));
                            v
                        }
                        Inst::Phi { incoming } => incoming.iter().map(|i| i.1).collect(),
                        _ => vec![],
                    };
                    if targets.iter().any(|t| t.0 as usize >= body.blocks.len()) {
                        errs.push(format!(
                            "@{}: block {bi}: branch or phi names a block that does not exist",
                            f.name
                        ));
                    }
                    if d.md.iter().any(|(k, n)| {
                        *k as usize >= self.md_kinds.len() || n.0 as usize >= self.md.len()
                    }) {
                        errs.push(format!("@{}: block {bi}: bad metadata attachment", f.name));
                    }
                    for op in d.inst.operands() {
                        let ok = match op {
                            Value::Const(c) => (c.0 as usize) < self.consts.len(),
                            Value::Global(g) => (g.0 as usize) < self.globals.len(),
                            Value::Func(x) => (x.0 as usize) < self.functions.len(),
                            Value::Arg(a) => (a as usize) < body.arg_names.len(),
                            Value::Inst(x) => body
                                .insts
                                .get(x.0 as usize)
                                .is_some_and(|d| !self.is_void(d.ty)),
                        };
                        if !ok {
                            errs.push(format!(
                                "@{}: block {bi}: operand {op:?} does not exist",
                                f.name
                            ));
                        }
                    }
                }
                if n == 0 {
                    errs.push(format!("@{}: block {bi} is empty", f.name));
                }
            }
            let placed: usize = body.blocks.iter().map(|b| b.insts.len()).sum();
            if placed != body.insts.len() {
                errs.push(format!("@{}: instructions outside any block", f.name));
            }
        }
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }
}

/// Builds the body of one function. Every method returns a usable Value even on misuse (the
/// misuse is recorded in Module::errors).
pub struct FunctionBuilder<'m> {
    pub m: &'m mut Module,
    f: FuncId,
    cur: Option<BlockId>,
}

impl FunctionBuilder<'_> {
    pub fn func(&self) -> FuncId {
        self.f
    }

    fn body(&mut self) -> Option<&mut Body> {
        self.m
            .functions
            .get_mut(self.f.0 as usize)
            .and_then(|f| f.body.as_mut())
    }

    pub fn arg(&self, i: u32) -> Value {
        Value::Arg(i)
    }

    pub fn ty_of(&mut self, v: Value) -> TypeId {
        let f = self.f;
        self.m.value_type(Some(f), v)
    }

    fn unique_name(&mut self, name: &str) -> String {
        let base = if name.is_empty() || name.bytes().all(|c| c.is_ascii_digit()) {
            format!("v{name}")
        } else {
            name.to_string()
        };
        let Some(body) = self.body() else { return base };
        let n = body.used_names.entry(base.clone()).or_insert(0);
        *n += 1;
        if *n == 1 {
            base
        } else {
            format!("{base}{}", *n - 1)
        }
    }

    pub fn set_arg_name(&mut self, i: u32, name: &str) {
        let name = self.unique_name(name);
        if let Some(slot) = self.body().and_then(|b| b.arg_names.get_mut(i as usize)) {
            *slot = Some(name);
        }
    }

    pub fn add_block(&mut self, name: &str) -> BlockId {
        let name = if name.is_empty() {
            None
        } else {
            Some(self.unique_name(name))
        };
        let Some(body) = self.body() else {
            self.m.error("add_block on a declaration");
            return BlockId(0);
        };
        body.blocks.push(Block {
            name,
            insts: Vec::new(),
        });
        BlockId(body.blocks.len() as u32 - 1)
    }

    pub fn position_at_end(&mut self, b: BlockId) {
        self.cur = Some(b);
    }

    pub fn current_block(&self) -> Option<BlockId> {
        self.cur
    }

    /// Name an instruction result.
    pub fn set_name(&mut self, v: Value, name: &str) {
        let Value::Inst(i) = v else { return };
        let name = self.unique_name(name);
        if let Some(d) = self.body().and_then(|b| b.insts.get_mut(i.0 as usize)) {
            d.name = Some(name);
        }
    }

    /// Attach metadata of kind "kind" (e.g. "noalias") to an instruction.
    pub fn attach(&mut self, v: Value, kind: &str, node: MdId) {
        let k = self.m.md_kind(kind);
        let Value::Inst(i) = v else {
            self.m.error("metadata attachment on a non-instruction");
            return;
        };
        if let Some(d) = self.body().and_then(|b| b.insts.get_mut(i.0 as usize)) {
            d.md.retain(|(kk, _)| *kk != k);
            d.md.push((k, node));
        }
    }

    fn push(&mut self, inst: Inst, ty: TypeId) -> Value {
        let Some(b) = self.cur else {
            self.m.error("instruction with no insertion block");
            return self.m.undef(ty);
        };
        let Some(body) = self.body() else {
            return self.m.undef(ty);
        };
        let id = InstId(body.insts.len() as u32);
        body.insts.push(InstData {
            inst,
            ty,
            name: None,
            md: Vec::new(),
        });
        match body.blocks.get_mut(b.0 as usize) {
            Some(block) => block.insts.push(id),
            None => self.m.error("insertion block does not exist"),
        }
        Value::Inst(id)
    }

    fn check(&mut self, ok: bool, what: &str) {
        if !ok {
            let name = self
                .m
                .functions
                .get(self.f.0 as usize)
                .map(|f| f.name.clone())
                .unwrap_or_default();
            self.m.error(format!("@{name}: {what}"));
        }
    }

    pub fn bin(&mut self, op: BinOp, lhs: Value, rhs: Value, flags: u8) -> Value {
        let (lt, rt) = (self.ty_of(lhs), self.ty_of(rhs));
        let kind_ok = if op.is_float() {
            self.m.is_fp(lt)
        } else {
            self.m.is_int(lt)
        };
        self.check(
            lt == rt && kind_ok,
            &format!("{}: operand types", op.name()),
        );
        let flags_ok = if op.is_float() {
            true
        } else if op.wraps() {
            flags & !(NUW | NSW) == 0
        } else if op.exact() {
            flags & !EXACT == 0
        } else {
            flags == 0
        };
        self.check(flags_ok, &format!("{}: flags", op.name()));
        self.push(
            Inst::Bin {
                op,
                lhs,
                rhs,
                flags,
            },
            lt,
        )
    }

    pub fn add(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Add, a, b, 0)
    }
    pub fn sub(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Sub, a, b, 0)
    }
    pub fn mul(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Mul, a, b, 0)
    }
    pub fn and(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::And, a, b, 0)
    }
    pub fn or(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Or, a, b, 0)
    }
    pub fn xor(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Xor, a, b, 0)
    }
    pub fn shl(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::Shl, a, b, 0)
    }
    pub fn lshr(&mut self, a: Value, b: Value) -> Value {
        self.bin(BinOp::LShr, a, b, 0)
    }
    pub fn fbin(&mut self, op: BinOp, a: Value, b: Value, fmf: FastMath) -> Value {
        self.bin(op, a, b, fmf.0)
    }

    pub fn fneg(&mut self, val: Value, fmf: FastMath) -> Value {
        let t = self.ty_of(val);
        let ok = self.m.is_fp(t);
        self.check(ok, "fneg of a non-float");
        self.push(Inst::FNeg { val, fmf }, t)
    }

    pub fn cast(&mut self, op: CastOp, val: Value, to: TypeId) -> Value {
        let from = self.ty_of(val);
        let ok = cast_ok(self.m, op, from, to);
        self.check(ok, &format!("{}: invalid cast", op.name()));
        self.push(Inst::Cast { op, val, to }, to)
    }

    fn cmp_result(&mut self, t: TypeId) -> TypeId {
        let i1 = self.m.i1();
        match *self.m.type_of(t) {
            Type::Vector { len, .. } => self.m.vector(len, i1),
            _ => i1,
        }
    }

    pub fn icmp(&mut self, pred: IntPred, lhs: Value, rhs: Value) -> Value {
        let (lt, rt) = (self.ty_of(lhs), self.ty_of(rhs));
        let ok = lt == rt && (self.m.is_int(lt) || self.m.pointee(lt).is_some());
        self.check(ok, "icmp: operand types");
        let ty = self.cmp_result(lt);
        self.push(Inst::ICmp { pred, lhs, rhs }, ty)
    }

    pub fn fcmp(&mut self, pred: FloatPred, lhs: Value, rhs: Value, fmf: FastMath) -> Value {
        let (lt, rt) = (self.ty_of(lhs), self.ty_of(rhs));
        let ok = lt == rt && self.m.is_fp(lt);
        self.check(ok, "fcmp: operand types");
        let ty = self.cmp_result(lt);
        self.push(
            Inst::FCmp {
                pred,
                lhs,
                rhs,
                fmf,
            },
            ty,
        )
    }

    pub fn select(&mut self, cond: Value, t: Value, f: Value) -> Value {
        let (ct, tt, ft) = (self.ty_of(cond), self.ty_of(t), self.ty_of(f));
        let i1 = self.m.i1();
        let cond_ok = ct == i1 || self.m.scalar_of(ct) == i1;
        self.check(cond_ok && tt == ft, "select: operand types");
        self.push(Inst::Select { cond, t, f }, tt)
    }

    /// A phi of type ty; add incoming values with add_incoming (also after later blocks exist).
    pub fn phi(&mut self, ty: TypeId) -> Value {
        let ok = self.m.is_first_class(ty);
        self.check(ok, "phi of a non-first-class type");
        self.push(
            Inst::Phi {
                incoming: Vec::new(),
            },
            ty,
        )
    }

    pub fn add_incoming(&mut self, phi: Value, v: Value, from: BlockId) {
        let Value::Inst(i) = phi else {
            self.m.error("add_incoming on a non-phi");
            return;
        };
        let vt = self.ty_of(v);
        let f = self.f;
        let pt = self.m.value_type(Some(f), phi);
        self.check(vt == pt, "phi: incoming type");
        let ok = match self.body().and_then(|b| b.insts.get_mut(i.0 as usize)) {
            Some(InstData {
                inst: Inst::Phi { incoming },
                ..
            }) => {
                incoming.push((v, from));
                true
            }
            _ => false,
        };
        self.check(ok, "add_incoming on a non-phi");
    }

    pub fn alloca(&mut self, ty: TypeId, align: u32) -> Value {
        let ok = align.is_power_of_two() && self.m.is_first_class(ty);
        self.check(ok, "alloca: type or alignment");
        let p = self.m.ptr(ty, 0);
        let count = self.m.const_i32(1);
        self.push(Inst::Alloca { ty, count, align }, p)
    }

    pub fn load(&mut self, ptr: Value, align: u32, volatile: bool) -> Value {
        let pt = self.ty_of(ptr);
        let ty = match self.m.pointee(pt) {
            Some((t, _)) => t,
            None => {
                self.check(false, "load from a non-pointer");
                self.m.void()
            }
        };
        let ok = align.is_power_of_two() && self.m.is_first_class(ty);
        self.check(ok, "load: alignment or pointee type");
        self.push(
            Inst::Load {
                ptr,
                align,
                volatile,
            },
            ty,
        )
    }

    pub fn store(&mut self, val: Value, ptr: Value, align: u32, volatile: bool) {
        let (vt, pt) = (self.ty_of(val), self.ty_of(ptr));
        let ok = self.m.pointee(pt).map(|p| p.0) == Some(vt) && align.is_power_of_two();
        self.check(
            ok,
            "store: value type differs from the pointee, or bad alignment",
        );
        let void = self.m.void();
        self.push(
            Inst::Store {
                val,
                ptr,
                align,
                volatile,
            },
            void,
        );
    }

    /// getelementptr: the first index steps over the pointer, the rest walk into the pointee.
    pub fn gep(&mut self, inbounds: bool, base: Value, indices: &[Value]) -> Value {
        let bt = self.ty_of(base);
        let Some((source, addrspace)) = self.m.pointee(bt) else {
            self.check(false, "gep on a non-pointer");
            return self.m.undef(bt);
        };
        let mut cur = source;
        let mut ok = !indices.is_empty();
        for (k, &ix) in indices.iter().enumerate() {
            let it = self.ty_of(ix);
            ok &= self.m.is_int(it) && !matches!(self.m.type_of(it), Type::Vector { .. });
            if k == 0 {
                continue;
            }
            cur = match self.m.type_of(cur).clone() {
                Type::Array { elem, .. } | Type::Vector { elem, .. } => elem,
                Type::Struct { elems, .. } => {
                    let field = match ix {
                        Value::Const(c) => match self.m.consts.get(c.0 as usize) {
                            Some(Const::Int { ty, bits })
                                if *self.m.type_of(*ty) == Type::Int(32) =>
                            {
                                Some(*bits as usize)
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    match field.and_then(|i| elems.get(i).copied()) {
                        Some(t) => t,
                        None => {
                            ok = false;
                            cur
                        }
                    }
                }
                _ => {
                    ok = false;
                    cur
                }
            };
        }
        self.check(ok, "gep: indices do not fit the type");
        let rt = self.m.ptr(cur, addrspace);
        self.push(
            Inst::Gep {
                inbounds,
                source,
                base,
                indices: indices.to_vec(),
            },
            rt,
        )
    }

    /// A direct call. Returns the result (an unusable value for void functions).
    pub fn call(
        &mut self,
        callee: FuncId,
        args: &[Value],
        attrs: AttrList,
        fmf: FastMath,
    ) -> Value {
        let Some((ret, params, vararg)) = self.m.fn_signature(callee) else {
            self.check(false, "call of an unknown function");
            let v = self.m.void();
            return self.m.undef(v);
        };
        let mut ok = if vararg {
            args.len() >= params.len()
        } else {
            args.len() == params.len()
        };
        for (a, p) in args.iter().zip(&params) {
            ok &= self.ty_of(*a) == *p;
        }
        self.check(ok, "call: argument types differ from the callee's");
        self.push(
            Inst::Call {
                callee,
                args: args.to_vec(),
                attrs: attrs.normalized(),
                fmf,
                tail: false,
            },
            ret,
        )
    }

    pub fn extract_element(&mut self, vec: Value, idx: Value) -> Value {
        let vt = self.ty_of(vec);
        let ty = match *self.m.type_of(vt) {
            Type::Vector { elem, .. } => elem,
            _ => {
                self.check(false, "extractelement of a non-vector");
                vt
            }
        };
        let it = self.ty_of(idx);
        let ok = self.m.is_int(it);
        self.check(ok, "extractelement: index type");
        self.push(Inst::ExtractElement { vec, idx }, ty)
    }

    pub fn insert_element(&mut self, vec: Value, val: Value, idx: Value) -> Value {
        let (vt, et, it) = (self.ty_of(vec), self.ty_of(val), self.ty_of(idx));
        let ok = matches!(self.m.type_of(vt), Type::Vector { elem, .. } if *elem == et)
            && self.m.is_int(it);
        self.check(ok, "insertelement: operand types");
        self.push(Inst::InsertElement { vec, val, idx }, vt)
    }

    pub fn shuffle(&mut self, a: Value, b: Value, mask: &[i32]) -> Value {
        let (at, bt) = (self.ty_of(a), self.ty_of(b));
        let elem = match *self.m.type_of(at) {
            Type::Vector { elem, .. } => elem,
            _ => {
                self.check(false, "shufflevector of a non-vector");
                at
            }
        };
        self.check(at == bt, "shufflevector: operand types differ");
        let lanes = match *self.m.type_of(at) {
            Type::Vector { len, .. } => i64::from(len) * 2,
            _ => 0,
        };
        self.check(
            !mask.is_empty()
                && mask
                    .iter()
                    .all(|&k| k == -1 || (0..lanes).contains(&i64::from(k))),
            "shufflevector: empty mask or mask index out of range",
        );
        let i32t = self.m.i32();
        let mt = self.m.vector(mask.len().max(1) as u32, i32t);
        let elems: Vec<Value> = mask
            .iter()
            .map(|&k| {
                if k == -1 {
                    self.m.konst(Const::Undef(i32t))
                } else {
                    self.m.const_i32(k)
                }
            })
            .collect();
        let mv = if mask.is_empty() {
            self.m.konst(Const::Undef(mt))
        } else {
            self.m.const_aggregate(mt, &elems)
        };
        let Value::Const(mask) = mv else { return mv };
        let rt = self.m.vector(mask_len(self.m, mask), elem);
        self.push(Inst::ShuffleVector { a, b, mask }, rt)
    }

    pub fn extract_value(&mut self, agg: Value, idx: &[u32]) -> Value {
        let at = self.ty_of(agg);
        let ty = aggregate_path(self.m, at, idx);
        self.check(ty.is_some(), "extractvalue: bad index path");
        let ty = ty.unwrap_or(at);
        self.push(
            Inst::ExtractValue {
                agg,
                idx: idx.to_vec(),
            },
            ty,
        )
    }

    pub fn insert_value(&mut self, agg: Value, val: Value, idx: &[u32]) -> Value {
        let (at, vt) = (self.ty_of(agg), self.ty_of(val));
        let ok = aggregate_path(self.m, at, idx) == Some(vt);
        self.check(ok, "insertvalue: bad index path or value type");
        self.push(
            Inst::InsertValue {
                agg,
                val,
                idx: idx.to_vec(),
            },
            at,
        )
    }

    pub fn br(&mut self, to: BlockId) {
        let v = self.m.void();
        self.push(Inst::Br(to), v);
    }

    pub fn cond_br(&mut self, cond: Value, t: BlockId, f: BlockId) {
        let ct = self.ty_of(cond);
        let i1 = self.m.i1();
        self.check(ct == i1, "br: condition is not i1");
        let v = self.m.void();
        self.push(Inst::CondBr { cond, t, f }, v);
    }

    pub fn switch(&mut self, cond: Value, default: BlockId, cases: &[(i64, BlockId)]) {
        let ct = self.ty_of(cond);
        let ok = matches!(self.m.type_of(ct), Type::Int(_));
        self.check(ok, "switch on a non-integer");
        let mut cs = Vec::with_capacity(cases.len());
        for &(v, b) in cases {
            let c = self.m.const_int(ct, v);
            if let Value::Const(id) = c {
                cs.push((id, b));
            }
        }
        let mut seen: Vec<ConstId> = cs.iter().map(|c| c.0).collect();
        seen.sort();
        seen.dedup();
        self.check(seen.len() == cs.len(), "switch: duplicate case value");
        let v = self.m.void();
        self.push(
            Inst::Switch {
                cond,
                default,
                cases: cs,
            },
            v,
        );
    }

    pub fn ret(&mut self, v: Option<Value>) {
        let f = self.f;
        let ret = self.m.fn_signature(f).map(|s| s.0);
        let got = match v {
            Some(v) => self.ty_of(v),
            None => self.m.void(),
        };
        self.check(ret == Some(got), "ret: type differs from the function's");
        let void = self.m.void();
        self.push(Inst::Ret(v), void);
    }

    pub fn unreachable(&mut self) {
        let v = self.m.void();
        self.push(Inst::Unreachable, v);
    }
}

fn mask_len(m: &Module, mask: ConstId) -> u32 {
    match m.consts.get(mask.0 as usize).map(|c| m.type_of(c.ty())) {
        Some(Type::Vector { len, .. }) => *len,
        _ => 0,
    }
}

/// The type at an extractvalue/insertvalue index path.
fn aggregate_path(m: &Module, mut t: TypeId, idx: &[u32]) -> Option<TypeId> {
    if idx.is_empty() {
        return None;
    }
    for &i in idx {
        t = match m.type_of(t) {
            Type::Struct { elems, .. } => *elems.get(i as usize)?,
            Type::Array { len, elem } if u64::from(i) < *len => *elem,
            _ => return None,
        };
    }
    Some(t)
}

fn cast_ok(m: &Module, op: CastOp, from: TypeId, to: TypeId) -> bool {
    let shape = |t: TypeId| match m.type_of(t) {
        Type::Vector { len, elem } => (Some(*len), *elem),
        _ => (None, t),
    };
    let ((fl, fs), (tl, ts)) = (shape(from), shape(to));
    if fl != tl {
        return op == CastOp::BitCast
            && size_bits(m, from).is_some()
            && size_bits(m, from) == size_bits(m, to);
    }
    let int_w = |t: TypeId| match m.type_of(t) {
        Type::Int(w) => Some(*w),
        _ => None,
    };
    let fp_w = |t: TypeId| match m.type_of(t) {
        Type::Half => Some(16),
        Type::Float => Some(32),
        Type::Double => Some(64),
        _ => None,
    };
    let ptr = |t: TypeId| m.pointee(t);
    match op {
        CastOp::Trunc => matches!((int_w(fs), int_w(ts)), (Some(a), Some(b)) if a > b),
        CastOp::ZExt | CastOp::SExt => {
            matches!((int_w(fs), int_w(ts)), (Some(a), Some(b)) if a < b)
        }
        CastOp::FpTrunc => matches!((fp_w(fs), fp_w(ts)), (Some(a), Some(b)) if a > b),
        CastOp::FpExt => matches!((fp_w(fs), fp_w(ts)), (Some(a), Some(b)) if a < b),
        CastOp::FpToUi | CastOp::FpToSi => fp_w(fs).is_some() && int_w(ts).is_some(),
        CastOp::UiToFp | CastOp::SiToFp => int_w(fs).is_some() && fp_w(ts).is_some(),
        CastOp::PtrToInt => ptr(fs).is_some() && int_w(ts).is_some(),
        CastOp::IntToPtr => int_w(fs).is_some() && ptr(ts).is_some(),
        CastOp::BitCast => match (ptr(fs), ptr(ts)) {
            (Some((_, a)), Some((_, b))) => a == b,
            (None, None) => size_bits(m, from).is_some() && size_bits(m, from) == size_bits(m, to),
            _ => false,
        },
        CastOp::AddrSpaceCast => {
            matches!((ptr(fs), ptr(ts)), (Some((_, a)), Some((_, b))) if a != b)
        }
    }
}

/// Bit size of a scalar or vector of scalars (bitcast compatibility).
fn size_bits(m: &Module, t: TypeId) -> Option<u64> {
    match m.type_of(t) {
        Type::Int(w) => Some(u64::from(*w)),
        Type::Half => Some(16),
        Type::Float => Some(32),
        Type::Double => Some(64),
        Type::Vector { len, elem } => size_bits(m, *elem)?.checked_mul(u64::from(*len)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module() -> Module {
        Module::new("t", "air64-apple-macosx14.0.0", "e")
    }

    #[test]
    fn types_and_constants_are_interned() {
        let mut m = module();
        let a = m.i32();
        let b = m.int(32);
        assert_eq!(a, b);
        assert_eq!(m.const_i32(5), m.const_u32(5));
        assert_ne!(m.const_i32(-1), m.const_i64(-1));
        let t = m.i1();
        assert_eq!(m.const_bool(true), m.const_int(t, -1));
        let x = m.md_string("air.kernel");
        assert_eq!(x, m.md_string("air.kernel"));
        let n1 = m.md_tuple(&[x]);
        assert_eq!(n1, m.md_tuple(&[x]));
        assert_ne!(m.md_distinct(vec![Some(x)]), m.md_distinct(vec![Some(x)]));
        assert!(m.verify().is_ok());
    }

    #[test]
    fn misuse_is_recorded_not_panicked() {
        let mut m = module();
        let i32t = m.i32();
        let f32t = m.float();
        let v = m.void();
        let fty = m.function_type(v, vec![i32t, f32t], false);
        let f = m.define("k", fty, Linkage::External, AttrList::default());
        let mut b = m.builder(f);
        let e = b.add_block("entry");
        b.position_at_end(e);
        b.add(Value::Arg(0), Value::Arg(1));
        b.load(Value::Arg(0), 4, false);
        b.ret(None);
        let errs = m.verify().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("add: operand types")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("load from a non-pointer")),
            "{errs:?}"
        );
    }

    #[test]
    fn terminators_are_checked() {
        let mut m = module();
        let v = m.void();
        let fty = m.function_type(v, vec![], false);
        let f = m.define("k", fty, Linkage::External, AttrList::default());
        let mut b = m.builder(f);
        let e = b.add_block("entry");
        b.position_at_end(e);
        b.ret(None);
        b.ret(None);
        assert!(m.verify().is_err());
    }

    #[test]
    fn gep_walks_structs_and_arrays() {
        let mut m = module();
        let i32t = m.i32();
        let f32t = m.float();
        let arr = m.array(4, f32t);
        let st = m.struct_type(vec![i32t, arr], false);
        let p = m.ptr(st, 1);
        let v = m.void();
        let fty = m.function_type(v, vec![p], false);
        let f = m.define("k", fty, Linkage::External, AttrList::default());
        let zero = m.const_i32(0);
        let one = m.const_i32(1);
        let two = m.const_i32(2);
        let mut b = m.builder(f);
        let e = b.add_block("entry");
        b.position_at_end(e);
        let g = b.gep(true, Value::Arg(0), &[zero, one, two]);
        let gt = b.ty_of(g);
        b.ret(None);
        assert_eq!(m.pointee(gt), Some((f32t, 1)));
        assert!(m.verify().is_ok(), "{:?}", m.errors);
    }

    #[test]
    fn names_are_made_unique() {
        let mut m = module();
        let v = m.void();
        let fty = m.function_type(v, vec![], false);
        let f = m.define("k", fty, Linkage::External, AttrList::default());
        let mut b = m.builder(f);
        let a = b.add_block("bb");
        let c = b.add_block("bb");
        let d = b.add_block("7");
        b.position_at_end(a);
        b.br(c);
        b.position_at_end(c);
        b.br(d);
        b.position_at_end(d);
        b.ret(None);
        let body = m.functions[0].body.as_ref().unwrap();
        let names: Vec<_> = body
            .blocks
            .iter()
            .map(|b| b.name.clone().unwrap())
            .collect();
        assert_eq!(names, ["bb", "bb1", "v7"]);
    }
}
