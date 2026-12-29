//! A readable LLVM-like listing of a parsed module, for diagnostics and the `dxil-dump`
//! example (not LLVM's exact syntax).

use std::fmt::Write as _;

use crate::ir::{Body, Const, Md, Module, Op, Type, TypeId, ValueId, ValueKind};

pub fn type_name(m: &Module, t: TypeId) -> String {
    type_name_depth(m, t, 0)
}

fn type_name_depth(m: &Module, t: TypeId, depth: u32) -> String {
    if depth > 8 {
        return "...".into();
    }
    let d = depth.saturating_add(1);
    match m.ty(t) {
        Type::Void => "void".into(),
        Type::Half => "half".into(),
        Type::Float => "float".into(),
        Type::Double => "double".into(),
        Type::Int(w) => format!("i{w}"),
        Type::Label => "label".into(),
        Type::Metadata => "metadata".into(),
        Type::Pointer { pointee, addrspace } => {
            if *addrspace == 0 {
                format!("{}*", type_name_depth(m, *pointee, d))
            } else {
                format!(
                    "{} addrspace({addrspace})*",
                    type_name_depth(m, *pointee, d)
                )
            }
        }
        Type::Array { len, elem } => format!("[{len} x {}]", type_name_depth(m, *elem, d)),
        Type::Vector { len, elem } => format!("<{len} x {}>", type_name_depth(m, *elem, d)),
        Type::Struct { name: Some(n), .. } => format!("%{n}"),
        Type::Struct { elems, .. } => format!(
            "{{ {} }}",
            elems
                .iter()
                .map(|e| type_name_depth(m, *e, d))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Type::Function { ret, params, .. } => format!(
            "{} ({})",
            type_name_depth(m, *ret, d),
            params
                .iter()
                .map(|e| type_name_depth(m, *e, d))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Type::Opaque { .. } => "opaque".into(),
        Type::Unsupported(c) => format!("unsupported{c}"),
    }
}

fn val(m: &Module, body: Option<&Body>, v: ValueId) -> String {
    match m.value(body, v).map(|x| &x.kind) {
        Some(ValueKind::Const(c)) => match c {
            Const::Int(i) => format!("{i}"),
            Const::Float(b) => format!("0x{b:x}"),
            Const::Undef => "undef".into(),
            Const::Null => "null".into(),
            _ => format!("c{v}"),
        },
        Some(ValueKind::Function(f)) => match m.functions.get(*f) {
            Some(f) => format!("@{}", f.name),
            None => format!("@f{f}"),
        },
        Some(ValueKind::Global(_)) => format!("@g{v}"),
        _ => format!("%{v}"),
    }
}

pub fn module(m: &Module) -> String {
    let mut s = String::new();
    for (i, f) in m.functions.iter().enumerate() {
        let _ = writeln!(
            s,
            "{} @{} : {}  ; fn {i}",
            if f.is_proto { "declare" } else { "define" },
            f.name,
            type_name(m, f.ty)
        );
        if let Some(b) = &f.body {
            for (bi, bb) in b.blocks.iter().enumerate() {
                let _ = writeln!(s, " bb{bi}:");
                for inst in &bb.insts {
                    let lhs = match inst.result {
                        Some(r) => format!("%{r} = "),
                        None => String::new(),
                    };
                    let body = Some(b);
                    let v = |x: ValueId| val(m, body, x);
                    let rhs = match &inst.op {
                        Op::Call { callee, args } => format!(
                            "call {}({})",
                            v(*callee),
                            args.iter().map(|a| v(*a)).collect::<Vec<_>>().join(", ")
                        ),
                        Op::Binop { op, l, r, .. } => format!("{op:?} {}, {}", v(*l), v(*r)),
                        Op::Cast { op, val } => format!("{op:?} {}", v(*val)),
                        Op::Cmp { pred, l, r } => format!("cmp{} {}, {}", pred.0, v(*l), v(*r)),
                        Op::Phi { incoming } => format!(
                            "phi {}",
                            incoming
                                .iter()
                                .map(|(x, b)| format!("[{}, bb{b}]", v(*x)))
                                .collect::<Vec<_>>()
                                .join(" ")
                        ),
                        other => format!("{other:?}"),
                    };
                    let _ = writeln!(s, "   {lhs}{rhs} : {}", type_name(m, inst.ty));
                }
            }
        }
    }
    for (name, ids) in &m.named_metadata {
        let _ = writeln!(s, "!{name} = {ids:?}");
    }
    for (i, md) in m.metadata.iter().enumerate() {
        let t = match md {
            Md::String(b) => format!("!\"{}\"", String::from_utf8_lossy(b)),
            Md::Value { ty, val: x } => format!("{} {}", type_name(m, *ty), val(m, None, *x)),
            Md::Node { ops, .. } => format!(
                "!{{{}}}",
                ops.iter()
                    .map(|o| o.map_or("null".to_string(), |o| format!("!{o}")))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Md::Other(c) => format!("<record {c}>"),
        };
        let _ = writeln!(s, "!{i} = {t}");
    }
    s
}
