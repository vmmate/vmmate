//! Print a module as LLVM 15 textual IR with typed pointers. The text is for people and for the
//! cross-check against LLVM: llvm-as(print(m)) must equal our own bitcode after llvm-dis.

use std::collections::HashMap;
use std::fmt::Write;

use crate::bitcode::{metadata_order, sext};
use crate::ir::{
    Attr, AttrSet, Const, ConstId, FastMath, FuncId, Inst, Md, MdId, Module, Type, TypeId, Value,
};

pub fn print(m: &Module) -> String {
    let mut p = Printer {
        m,
        out: String::new(),
    };
    p.module();
    p.out
}

struct Printer<'a> {
    m: &'a Module,
    out: String,
}

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'$' | b'.' | b'_')
}

/// A name after its sigil, quoted when it needs to be.
pub fn ident(name: &str) -> String {
    let b = name.as_bytes();
    if !b.is_empty() && b.iter().all(|&c| ident_char(c)) && !b[0].is_ascii_digit() {
        return name.to_string();
    }
    let mut s = String::from("\"");
    s.push_str(&escape(b));
    s.push('"');
    s
}

/// LLVM string escaping: printable ASCII except '"' and '\' as is, the rest as \XX.
pub fn escape(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b {
        if (0x20..0x7f).contains(&c) && c != b'"' && c != b'\\' {
            s.push(c as char);
        } else {
            let _ = write!(s, "\\{c:02X}");
        }
    }
    s
}

pub fn fmf_text(f: FastMath) -> String {
    if f.0 & FastMath::FAST.0 == FastMath::FAST.0 {
        return "fast ".into();
    }
    let mut s = String::new();
    for (bit, name) in [
        (FastMath::REASSOC, "reassoc"),
        (FastMath::NNAN, "nnan"),
        (FastMath::NINF, "ninf"),
        (FastMath::NSZ, "nsz"),
        (FastMath::ARCP, "arcp"),
        (FastMath::CONTRACT, "contract"),
        (FastMath::AFN, "afn"),
    ] {
        if f.0 & bit != 0 {
            s.push_str(name);
            s.push(' ');
        }
    }
    s
}

impl Printer<'_> {
    fn ty(&self, t: TypeId) -> String {
        match self.m.type_of(t) {
            Type::Void => "void".into(),
            Type::Half => "half".into(),
            Type::Float => "float".into(),
            Type::Double => "double".into(),
            Type::Label => "label".into(),
            Type::Metadata => "metadata".into(),
            Type::Int(w) => format!("i{w}"),
            Type::Ptr { pointee, addrspace } => {
                if *addrspace == 0 {
                    format!("{}*", self.ty(*pointee))
                } else {
                    format!("{} addrspace({addrspace})*", self.ty(*pointee))
                }
            }
            Type::Vector { len, elem } => format!("<{len} x {}>", self.ty(*elem)),
            Type::Array { len, elem } => format!("[{len} x {}]", self.ty(*elem)),
            Type::Struct { name: Some(n), .. } | Type::Opaque(n) => format!("%{}", ident(n)),
            Type::Struct {
                name: None,
                packed,
                elems,
            } => self.struct_body(*packed, elems),
            Type::Function {
                ret,
                params,
                vararg,
            } => {
                let mut ps: Vec<String> = params.iter().map(|p| self.ty(*p)).collect();
                if *vararg {
                    ps.push("...".into());
                }
                format!("{} ({})", self.ty(*ret), ps.join(", "))
            }
        }
    }

    fn struct_body(&self, packed: bool, elems: &[TypeId]) -> String {
        let inner: Vec<String> = elems.iter().map(|e| self.ty(*e)).collect();
        match (packed, inner.is_empty()) {
            (false, true) => "{}".into(),
            (true, true) => "<{}>".into(),
            (false, false) => format!("{{ {} }}", inner.join(", ")),
            (true, false) => format!("<{{ {} }}>", inner.join(", ")),
        }
    }

    fn konst(&self, c: ConstId) -> String {
        let Some(k) = self.m.consts.get(c.0 as usize) else {
            return "undef".into();
        };
        match k {
            Const::Int { ty, bits } => match self.m.type_of(*ty) {
                Type::Int(1) => {
                    if *bits & 1 == 1 {
                        "true".into()
                    } else {
                        "false".into()
                    }
                }
                Type::Int(w) => sext(*bits, *w).to_string(),
                _ => "undef".into(),
            },
            Const::Float { ty, bits } => match self.m.type_of(*ty) {
                Type::Half => format!("0xH{:04X}", bits & 0xffff),
                Type::Float => format!(
                    "0x{:016X}",
                    f64::from(f32::from_bits(*bits as u32)).to_bits()
                ),
                _ => format!("0x{bits:016X}"),
            },
            Const::Null(t) => match self.m.type_of(*t) {
                Type::Ptr { .. } => "null".into(),
                _ => "zeroinitializer".into(),
            },
            Const::Undef(_) => "undef".into(),
            Const::Poison(_) => "poison".into(),
            Const::Aggregate { ty, elems } => {
                let inner: Vec<String> = elems
                    .iter()
                    .map(|e| {
                        format!(
                            "{} {}",
                            self.ty(self.m.consts.get(e.0 as usize).map_or(TypeId(0), Const::ty)),
                            self.konst(*e)
                        )
                    })
                    .collect();
                match self.m.type_of(*ty) {
                    Type::Vector { .. } => format!("<{}>", inner.join(", ")),
                    Type::Array { .. } => format!("[{}]", inner.join(", ")),
                    Type::Struct { packed: true, .. } => format!("<{{ {} }}>", inner.join(", ")),
                    _ => format!("{{ {} }}", inner.join(", ")),
                }
            }
        }
    }

    fn attrs(&self, s: &AttrSet) -> String {
        let mut parts = Vec::new();
        for a in s.attrs() {
            parts.push(match a {
                Attr::Enum(e) => e.name().to_string(),
                Attr::Int(crate::ir::IntAttr::Align, v) => format!("align {v}"),
                Attr::Int(crate::ir::IntAttr::Dereferenceable, v) => {
                    format!("dereferenceable({v})")
                }
                Attr::Int(crate::ir::IntAttr::DereferenceableOrNull, v) => {
                    format!("dereferenceable_or_null({v})")
                }
                Attr::Str(k, v) if v.is_empty() => format!("\"{}\"", escape(k.as_bytes())),
                Attr::Str(k, v) => {
                    format!("\"{}\"=\"{}\"", escape(k.as_bytes()), escape(v.as_bytes()))
                }
            });
        }
        parts.join(" ")
    }

    fn global_ref(&self, v: Value) -> String {
        match v {
            Value::Global(g) => format!(
                "@{}",
                ident(
                    self.m
                        .globals
                        .get(g.0 as usize)
                        .map_or("?", |g| g.name.as_str())
                )
            ),
            Value::Func(f) => format!(
                "@{}",
                ident(
                    self.m
                        .functions
                        .get(f.0 as usize)
                        .map_or("?", |f| f.name.as_str())
                )
            ),
            Value::Const(c) => self.konst(c),
            _ => "undef".into(),
        }
    }

    fn module_value_type(&self, v: Value) -> String {
        match v {
            Value::Const(c) => {
                self.ty(self.m.consts.get(c.0 as usize).map_or(TypeId(0), Const::ty))
            }
            Value::Global(g) => {
                let Some(g) = self.m.globals.get(g.0 as usize) else {
                    return "void".into();
                };
                let pt = self.ty(g.ty);
                if g.addrspace == 0 {
                    format!("{pt}*")
                } else {
                    format!("{pt} addrspace({})*", g.addrspace)
                }
            }
            Value::Func(f) => format!(
                "{}*",
                self.ty(self
                    .m
                    .functions
                    .get(f.0 as usize)
                    .map_or(TypeId(0), |f| f.ty))
            ),
            _ => "void".into(),
        }
    }

    fn module(&mut self) {
        let m = self.m;
        let _ = writeln!(
            self.out,
            "source_filename = \"{}\"",
            escape(m.source_filename.as_bytes())
        );
        let _ = writeln!(
            self.out,
            "target datalayout = \"{}\"",
            escape(m.datalayout.as_bytes())
        );
        let _ = writeln!(
            self.out,
            "target triple = \"{}\"",
            escape(m.triple.as_bytes())
        );
        let mut named = false;
        for t in &m.types {
            let (n, body) = match t {
                Type::Struct {
                    name: Some(n),
                    packed,
                    elems,
                } => (n, self.struct_body(*packed, elems)),
                Type::Opaque(n) => (n, "opaque".to_string()),
                _ => continue,
            };
            if !named {
                self.out.push('\n');
                named = true;
            }
            let _ = writeln!(self.out, "%{} = type {}", ident(n), body);
        }
        if !m.globals.is_empty() {
            self.out.push('\n');
        }
        for g in &m.globals {
            let mut s = format!("@{} = {}", ident(&g.name), g.linkage.keyword());
            if g.init.is_none() && g.linkage == crate::ir::Linkage::External {
                s.push_str("external ");
            }
            if g.unnamed_addr {
                s.push_str("unnamed_addr ");
            }
            if g.addrspace != 0 {
                let _ = write!(s, "addrspace({}) ", g.addrspace);
            }
            s.push_str(if g.constant { "constant " } else { "global " });
            s.push_str(&self.ty(g.ty));
            if let Some(c) = g.init {
                s.push(' ');
                s.push_str(&self.konst(c));
            }
            if let Some(a) = g.align {
                let _ = write!(s, ", align {a}");
            }
            let _ = writeln!(self.out, "{s}");
        }
        let md_order = metadata_order(m);
        let md_num: HashMap<MdId, usize> = md_order
            .iter()
            .filter(|id| matches!(m.md.get(id.0 as usize), Some(Md::Node { .. })))
            .enumerate()
            .map(|(i, id)| (*id, i))
            .collect();
        for fi in 0..m.functions.len() {
            self.out.push('\n');
            let text = self.function(FuncId(fi as u32), &md_num);
            self.out.push_str(&text);
        }
        if !m.named_md.is_empty() {
            self.out.push('\n');
        }
        for (name, list) in &m.named_md {
            let ops: Vec<String> = list
                .iter()
                .map(|n| format!("!{}", md_num.get(n).copied().unwrap_or(0)))
                .collect();
            let _ = writeln!(self.out, "!{} = !{{{}}}", ident_md(name), ops.join(", "));
        }
        if !md_num.is_empty() {
            self.out.push('\n');
        }
        let mut nodes: Vec<(usize, MdId)> = md_num.iter().map(|(id, n)| (*n, *id)).collect();
        nodes.sort();
        for (n, id) in nodes {
            if let Some(Md::Node { ops, distinct, .. }) = m.md.get(id.0 as usize) {
                let parts: Vec<String> = ops.iter().map(|o| self.md_operand(*o, &md_num)).collect();
                let d = if *distinct { "distinct " } else { "" };
                let _ = writeln!(self.out, "!{n} = {d}!{{{}}}", parts.join(", "));
            }
        }
    }

    fn md_operand(&self, o: Option<MdId>, md_num: &HashMap<MdId, usize>) -> String {
        let Some(o) = o else { return "null".into() };
        match self.m.md.get(o.0 as usize) {
            Some(Md::String(s)) => format!("!\"{}\"", escape(s)),
            Some(Md::Value(v)) => format!("{} {}", self.module_value_type(*v), self.global_ref(*v)),
            Some(Md::Node { .. }) => format!("!{}", md_num.get(&o).copied().unwrap_or(0)),
            None => "null".into(),
        }
    }

    fn function(&self, f: FuncId, md_num: &HashMap<MdId, usize>) -> String {
        let mut out = String::new();
        let m = self.m;
        let Some(func) = m.functions.get(f.0 as usize) else {
            return out;
        };
        let Some((ret, params, vararg)) = m.fn_signature(f) else {
            return out;
        };
        let body = func.body.as_ref();
        // slot numbering: unnamed args, then per block the block (if unnamed) and its unnamed values
        let mut next = 0usize;
        let mut arg_names = Vec::new();
        for i in 0..params.len() {
            match body.and_then(|b| b.arg_names.get(i).cloned().flatten()) {
                Some(n) => arg_names.push(format!("%{}", ident(&n))),
                None => {
                    arg_names.push(format!("%{next}"));
                    next += 1;
                }
            }
        }
        let mut block_names = Vec::new();
        let mut inst_names: HashMap<u32, String> = HashMap::new();
        if let Some(b) = body {
            for blk in &b.blocks {
                match &blk.name {
                    Some(n) => block_names.push(ident(n)),
                    None => {
                        block_names.push(next.to_string());
                        next += 1;
                    }
                }
                for i in &blk.insts {
                    let Some(d) = b.insts.get(i.0 as usize) else {
                        continue;
                    };
                    if m.is_void(d.ty) {
                        continue;
                    }
                    let name = match &d.name {
                        Some(n) => format!("%{}", ident(n)),
                        None => {
                            next += 1;
                            format!("%{}", next - 1)
                        }
                    };
                    inst_names.insert(i.0, name);
                }
            }
        }
        let mut ps = Vec::new();
        for (i, p) in params.iter().enumerate() {
            let mut s = self.ty(*p);
            if let Some(a) = func.attrs.params.get(i)
                && !a.is_empty()
            {
                s.push(' ');
                s.push_str(&self.attrs(a));
            }
            if body.is_some() {
                s.push(' ');
                s.push_str(arg_names.get(i).map_or("", String::as_str));
            }
            ps.push(s);
        }
        if vararg {
            ps.push("...".into());
        }
        let ret_attrs = if func.attrs.ret.is_empty() {
            String::new()
        } else {
            format!("{} ", self.attrs(&func.attrs.ret))
        };
        let fn_attrs = if func.attrs.func.is_empty() {
            String::new()
        } else {
            format!(" {}", self.attrs(&func.attrs.func))
        };
        let head = format!(
            "{}{}{} @{}({}){}",
            func.linkage.keyword(),
            ret_attrs,
            self.ty(ret),
            ident(&func.name),
            ps.join(", "),
            fn_attrs
        );
        let Some(b) = body else {
            let _ = writeln!(out, "declare {head}");
            return out;
        };
        let _ = writeln!(out, "define {head} {{");
        let val = |v: Value| -> String {
            match v {
                Value::Arg(a) => arg_names.get(a as usize).cloned().unwrap_or_default(),
                Value::Inst(i) => inst_names.get(&i.0).cloned().unwrap_or_default(),
                other => self.global_ref(other),
            }
        };
        let vty = |v: Value| -> String {
            match v {
                Value::Arg(a) => self.ty(params.get(a as usize).copied().unwrap_or(TypeId(0))),
                Value::Inst(i) => self.ty(b.insts.get(i.0 as usize).map_or(TypeId(0), |d| d.ty)),
                other => self.module_value_type(other),
            }
        };
        let tv = |v: Value| format!("{} {}", vty(v), val(v));
        let label = |bb: crate::ir::BlockId| {
            format!(
                "label %{}",
                block_names.get(bb.0 as usize).cloned().unwrap_or_default()
            )
        };
        for (bi, blk) in b.blocks.iter().enumerate() {
            if bi > 0 {
                out.push('\n');
            }
            let _ = writeln!(out, "{}:", block_names.get(bi).map_or("", String::as_str));
            for i in &blk.insts {
                let Some(d) = b.insts.get(i.0 as usize) else {
                    continue;
                };
                let lhs = inst_names
                    .get(&i.0)
                    .map(|n| format!("{n} = "))
                    .unwrap_or_default();
                let text = match &d.inst {
                    Inst::Bin {
                        op,
                        lhs: a,
                        rhs: c,
                        flags,
                    } => {
                        let fl = if op.is_float() {
                            fmf_text(FastMath(*flags))
                        } else if op.wraps() {
                            let mut s = String::new();
                            if flags & crate::ir::NUW != 0 {
                                s.push_str("nuw ");
                            }
                            if flags & crate::ir::NSW != 0 {
                                s.push_str("nsw ");
                            }
                            s
                        } else if op.exact() && flags & crate::ir::EXACT != 0 {
                            "exact ".into()
                        } else {
                            String::new()
                        };
                        format!("{} {}{}, {}", op.name(), fl, tv(*a), val(*c))
                    }
                    Inst::FNeg { val: a, fmf } => format!("fneg {}{}", fmf_text(*fmf), tv(*a)),
                    Inst::Cast { op, val: a, to } => {
                        format!("{} {} to {}", op.name(), tv(*a), self.ty(*to))
                    }
                    Inst::ICmp {
                        pred,
                        lhs: a,
                        rhs: c,
                    } => format!("icmp {} {}, {}", pred.name(), tv(*a), val(*c)),
                    Inst::FCmp {
                        pred,
                        lhs: a,
                        rhs: c,
                        fmf,
                    } => {
                        format!(
                            "fcmp {}{} {}, {}",
                            fmf_text(*fmf),
                            pred.name(),
                            tv(*a),
                            val(*c)
                        )
                    }
                    Inst::Select { cond, t, f } => {
                        format!("select {}, {}, {}", tv(*cond), tv(*t), tv(*f))
                    }
                    Inst::Phi { incoming } => {
                        let parts: Vec<String> = incoming
                            .iter()
                            .map(|(v, bb)| {
                                format!(
                                    "[ {}, %{} ]",
                                    val(*v),
                                    block_names.get(bb.0 as usize).cloned().unwrap_or_default()
                                )
                            })
                            .collect();
                        format!("phi {} {}", self.ty(d.ty), parts.join(", "))
                    }
                    Inst::Alloca { ty, align, .. } => {
                        format!("alloca {}, align {align}", self.ty(*ty))
                    }
                    Inst::Load {
                        ptr,
                        align,
                        volatile,
                    } => format!(
                        "load {}{}, {}, align {align}",
                        if *volatile { "volatile " } else { "" },
                        self.ty(d.ty),
                        tv(*ptr)
                    ),
                    Inst::Store {
                        val: v,
                        ptr,
                        align,
                        volatile,
                    } => format!(
                        "store {}{}, {}, align {align}",
                        if *volatile { "volatile " } else { "" },
                        tv(*v),
                        tv(*ptr)
                    ),
                    Inst::Gep {
                        inbounds,
                        source,
                        base,
                        indices,
                    } => {
                        let mut s = format!(
                            "getelementptr {}{}, {}",
                            if *inbounds { "inbounds " } else { "" },
                            self.ty(*source),
                            tv(*base)
                        );
                        for ix in indices {
                            s.push_str(", ");
                            s.push_str(&tv(*ix));
                        }
                        s
                    }
                    Inst::Call {
                        callee,
                        args,
                        attrs,
                        fmf,
                        tail,
                    } => {
                        let Some((cret, cparams, cvararg)) = m.fn_signature(*callee) else {
                            continue;
                        };
                        let mut parts = Vec::new();
                        for (k, a) in args.iter().enumerate() {
                            let mut s = vty(*a);
                            if let Some(pa) = attrs.params.get(k)
                                && !pa.is_empty()
                            {
                                s.push(' ');
                                s.push_str(&self.attrs(pa));
                            }
                            s.push(' ');
                            s.push_str(&val(*a));
                            parts.push(s);
                        }
                        let callee_ty = if cvararg {
                            let mut ps: Vec<String> = cparams.iter().map(|p| self.ty(*p)).collect();
                            ps.push("...".into());
                            format!("{} ({})", self.ty(cret), ps.join(", "))
                        } else {
                            self.ty(cret)
                        };
                        let ra = if attrs.ret.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", self.attrs(&attrs.ret))
                        };
                        let fa = if attrs.func.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", self.attrs(&attrs.func))
                        };
                        format!(
                            "{}call {}{}{} @{}({}){}",
                            if *tail { "tail " } else { "" },
                            fmf_text(*fmf),
                            ra,
                            callee_ty,
                            ident(
                                m.functions
                                    .get(callee.0 as usize)
                                    .map_or("?", |f| f.name.as_str())
                            ),
                            parts.join(", "),
                            fa
                        )
                    }
                    Inst::ExtractElement { vec, idx } => {
                        format!("extractelement {}, {}", tv(*vec), tv(*idx))
                    }
                    Inst::InsertElement { vec, val: v, idx } => {
                        format!("insertelement {}, {}, {}", tv(*vec), tv(*v), tv(*idx))
                    }
                    Inst::ShuffleVector { a, b: c, mask } => {
                        let mt =
                            self.ty(m.consts.get(mask.0 as usize).map_or(TypeId(0), Const::ty));
                        format!(
                            "shufflevector {}, {}, {} {}",
                            tv(*a),
                            tv(*c),
                            mt,
                            self.konst(*mask)
                        )
                    }
                    Inst::ExtractValue { agg, idx } => {
                        let ix: Vec<String> = idx.iter().map(|i| i.to_string()).collect();
                        format!("extractvalue {}, {}", tv(*agg), ix.join(", "))
                    }
                    Inst::InsertValue { agg, val: v, idx } => {
                        let ix: Vec<String> = idx.iter().map(|i| i.to_string()).collect();
                        format!("insertvalue {}, {}, {}", tv(*agg), tv(*v), ix.join(", "))
                    }
                    Inst::Br(bb) => format!("br {}", label(*bb)),
                    Inst::CondBr { cond, t, f } => {
                        format!("br {}, {}, {}", tv(*cond), label(*t), label(*f))
                    }
                    Inst::Switch {
                        cond,
                        default,
                        cases,
                    } => {
                        let mut s = format!("switch {}, {} [", tv(*cond), label(*default));
                        for (c, bb) in cases {
                            let _ = write!(
                                s,
                                "\n    {} {}, {}",
                                vty(*cond),
                                self.konst(*c),
                                label(*bb)
                            );
                        }
                        s.push_str("\n  ]");
                        s
                    }
                    Inst::Ret(None) => "ret void".into(),
                    Inst::Ret(Some(v)) => format!("ret {}", tv(*v)),
                    Inst::Unreachable => "unreachable".into(),
                };
                let mut mds = String::new();
                for (k, n) in &d.md {
                    let kind = m.md_kinds.get(*k as usize).map_or("?", String::as_str);
                    let _ = write!(
                        mds,
                        ", !{} !{}",
                        ident_md(kind),
                        md_num.get(n).copied().unwrap_or(0)
                    );
                }
                let _ = writeln!(out, "  {lhs}{text}{mds}");
            }
        }
        out.push_str("}\n");
        out
    }
}

/// Metadata names allow the identifier characters only (no quoting); others are escaped.
fn ident_md(name: &str) -> String {
    let b = name.as_bytes();
    if !b.is_empty() && b.iter().all(|&c| ident_char(c) || c == b'\\') {
        return name.to_string();
    }
    escape(b)
}
