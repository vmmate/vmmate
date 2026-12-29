//! Module to LLVM bitcode in the typed-pointer encoding (the records LLVM 15 writes, version 2
//! with a string table), which is what Apple's metallib loader reads.
//!
//! Record layouts follow LLVM's open bitcode format (llvm/docs/BitCodeFormat.rst and the record
//! codes of LLVMBitCodes.h, Apache-2.0 WITH LLVM-exception, used as facts: no LLVM code). The
//! tests check every output against LLVM 15.0.6's own reader (llvm-dis, opt -verify) and
//! llvm-bcanalyzer when VMMATE_AIR_LLVM15 points at an LLVM 15 bin dir, and against a newer
//! llvm-dis with VMMATE_AIR_LLVM_DIS_NEW; without them only our structural reader runs.

use std::collections::HashMap;

use crate::bitstream::{Abbrev, AbbrevOp, BitWriter, signed_vbr};
use crate::ir::{
    Attr, AttrList, AttrSet, Const, ConstId, Inst, Md, MdId, Module, Type, TypeId, Value,
};

// block IDs
const MODULE_BLOCK: u32 = 8;
const PARAMATTR_BLOCK: u32 = 9;
const PARAMATTR_GROUP_BLOCK: u32 = 10;
const CONSTANTS_BLOCK: u32 = 11;
const FUNCTION_BLOCK: u32 = 12;
const IDENTIFICATION_BLOCK: u32 = 13;
const VALUE_SYMTAB_BLOCK: u32 = 14;
const METADATA_BLOCK: u32 = 15;
const METADATA_ATTACHMENT_BLOCK: u32 = 16;
const TYPE_BLOCK: u32 = 17;
const OPERAND_BUNDLE_TAGS_BLOCK: u32 = 21;
const METADATA_KIND_BLOCK: u32 = 22;
const STRTAB_BLOCK: u32 = 23;
const SYNC_SCOPE_NAMES_BLOCK: u32 = 26;

/// LLVM 15's operand bundle tags, in its fixed order.
const BUNDLE_TAGS: [&str; 8] = [
    "deopt",
    "funclet",
    "gc-transition",
    "cfguardtarget",
    "preallocated",
    "gc-live",
    "clang.arc.attachedcall",
    "ptrauth",
];

/// LLVM 15's fixed metadata kinds, written first with these IDs (as LLVM does); a module's own
/// kinds follow.
const FIXED_MD_KINDS: [&str; 36] = [
    "dbg",
    "tbaa",
    "prof",
    "fpmath",
    "range",
    "tbaa.struct",
    "invariant.load",
    "alias.scope",
    "noalias",
    "nontemporal",
    "llvm.mem.parallel_loop_access",
    "nonnull",
    "dereferenceable",
    "dereferenceable_or_null",
    "make.implicit",
    "unpredictable",
    "invariant.group",
    "align",
    "llvm.loop",
    "type",
    "section_prefix",
    "absolute_symbol",
    "associated",
    "callees",
    "irr_loop",
    "llvm.access.group",
    "callback",
    "llvm.preserve.access.index",
    "vcall_visibility",
    "noundef",
    "annotation",
    "nosanitize",
    "func_sanitize",
    "exclude",
    "memprof",
    "callsite",
];

/// Bitcode kind ID of each of the module's metadata kinds.
fn md_kind_ids(m: &Module) -> Vec<u64> {
    let mut next = FIXED_MD_KINDS.len() as u64;
    m.md_kinds
        .iter()
        .map(|k| match FIXED_MD_KINDS.iter().position(|f| f == k) {
            Some(i) => i as u64,
            None => {
                next += 1;
                next - 1
            }
        })
        .collect()
}

/// Options of the bitcode writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitcodeOptions {
    /// The producer string of the IDENTIFICATION block.
    pub producer: String,
    /// Wrap the bitcode in the Darwin wrapper header (0x0B17C0DE ...), padded to 16 bytes, as
    /// LLVM does for Apple triples.
    pub darwin_wrapper: bool,
}

impl Default for BitcodeOptions {
    fn default() -> Self {
        BitcodeOptions {
            producer: "LLVM15.0.6".to_string(),
            darwin_wrapper: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteError(pub Vec<String>);

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "module does not verify: {}", self.0.join("; "))
    }
}

impl std::error::Error for WriteError {}

/// Value numbering shared by the module and one function at a time.
struct Numbering {
    global_ids: HashMap<Value, u32>,
    module_consts: Vec<ConstId>,
    module_value_count: u32,
}

/// Encode the module. Fails only when the module does not verify.
pub fn write(m: &Module, opts: &BitcodeOptions) -> Result<Vec<u8>, WriteError> {
    m.verify().map_err(WriteError)?;
    let mut w = BitWriter::new();
    for b in *b"BC\xc0\xde" {
        w.emit(u64::from(b), 8);
    }
    write_identification(&mut w, &opts.producer);
    let mut strtab: Vec<u8> = Vec::new();
    write_module(&mut w, m, &mut strtab)?;
    w.enter_block(STRTAB_BLOCK, 3);
    let blob = w.define_abbrev(Abbrev(vec![AbbrevOp::Literal(1), AbbrevOp::Blob]));
    record_abbrev(&mut w, blob, &[1], Some(&strtab))?;
    w.exit_block();
    let bc = w.finish();
    Ok(if opts.darwin_wrapper {
        darwin_wrap(&bc)
    } else {
        bc
    })
}

/// The Darwin bitcode wrapper: magic, version 0, offset 20, size, CPU type ~0 (an unknown
/// architecture), then the bitcode, then zero padding to a multiple of 16 bytes.
pub fn darwin_wrap(bc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bc.len() + 36);
    for v in [0x0b17_c0de_u32, 0, 20, bc.len() as u32, u32::MAX] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(bc);
    while out.len() % 16 != 0 {
        out.push(0);
    }
    out
}

fn record_abbrev(
    w: &mut BitWriter,
    id: u32,
    vals: &[u64],
    blob: Option<&[u8]>,
) -> Result<Vec<usize>, WriteError> {
    w.record_abbrev(id, vals, blob)
        .map_err(|e| WriteError(vec![e.to_string()]))
}

fn str_ops(s: &[u8]) -> Vec<u64> {
    s.iter().map(|&c| u64::from(c)).collect()
}

fn write_identification(w: &mut BitWriter, producer: &str) {
    w.enter_block(IDENTIFICATION_BLOCK, 5);
    w.record(1, &str_ops(producer.as_bytes()));
    w.record(2, &[0]);
    w.exit_block();
}

fn encode_align(a: Option<u32>) -> u64 {
    match a {
        Some(a) if a > 0 => u64::from(a.trailing_zeros()) + 1,
        _ => 0,
    }
}

/// Module-level constants: everything global initializers and metadata reach, operands first.
fn collect_module_consts(m: &Module) -> Vec<ConstId> {
    let mut out = Vec::new();
    let mut seen = vec![false; m.consts.len()];
    for g in &m.globals {
        if let Some(c) = g.init {
            visit_const(m, c, &mut seen, &mut out);
        }
    }
    for md in &m.md {
        if let Md::Value(Value::Const(c)) = md {
            visit_const(m, *c, &mut seen, &mut out);
        }
    }
    out
}

fn visit_const(m: &Module, c: ConstId, seen: &mut [bool], out: &mut Vec<ConstId>) {
    let Some(s) = seen.get_mut(c.0 as usize) else {
        return;
    };
    if *s {
        return;
    }
    *s = true;
    if let Some(Const::Aggregate { elems, .. }) = m.consts.get(c.0 as usize) {
        for &e in elems {
            visit_const(m, e, seen, out);
        }
    }
    out.push(c);
}

fn write_module(w: &mut BitWriter, m: &Module, strtab: &mut Vec<u8>) -> Result<(), WriteError> {
    w.enter_block(MODULE_BLOCK, 3);
    w.record(1, &[2]);

    write_types(w, m);
    let attr_lists = write_attributes(w, m);

    // value numbering: global variables, then functions, then module constants
    let mut global_ids = HashMap::new();
    let mut next = 0u32;
    for i in 0..m.globals.len() {
        global_ids.insert(Value::Global(crate::ir::GlobalId(i as u32)), next);
        next += 1;
    }
    for i in 0..m.functions.len() {
        global_ids.insert(Value::Func(crate::ir::FuncId(i as u32)), next);
        next += 1;
    }
    let module_consts = collect_module_consts(m);
    for &c in &module_consts {
        global_ids.insert(Value::Const(c), next);
        next += 1;
    }
    let num = Numbering {
        global_ids,
        module_consts,
        module_value_count: next,
    };

    // module info
    if !m.triple.is_empty() {
        w.record(2, &str_ops(m.triple.as_bytes()));
    }
    if !m.datalayout.is_empty() {
        w.record(3, &str_ops(m.datalayout.as_bytes()));
    }
    if !m.source_filename.is_empty() {
        w.record(16, &str_ops(m.source_filename.as_bytes()));
    }
    for g in &m.globals {
        let off = strtab.len() as u64;
        strtab.extend_from_slice(g.name.as_bytes());
        let init = match g.init {
            Some(c) => u64::from(num.global_ids[&Value::Const(c)]) + 1,
            None => 0,
        };
        let mut rec = vec![
            off,
            g.name.len() as u64,
            u64::from(g.ty.0),
            u64::from(g.addrspace) << 2 | 2 | u64::from(g.constant),
            init,
            g.linkage.code(),
            encode_align(g.align),
            0,
        ];
        if g.unnamed_addr {
            // visibility, thread_local, unnamed_addr (1 = global), externally_initialized,
            // dllstorageclass, comdat, attributes, dso_local
            rec.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 0]);
        }
        w.record(7, &rec);
    }
    for f in &m.functions {
        let off = strtab.len() as u64;
        strtab.extend_from_slice(f.name.as_bytes());
        let attrs = attr_list_id(&attr_lists, &f.attrs);
        w.record(
            8,
            &[
                off,
                f.name.len() as u64,
                u64::from(f.ty.0),
                0,
                u64::from(f.body.is_none()),
                f.linkage.code(),
                attrs,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
        );
    }
    let has_bodies = m.functions.iter().any(|f| f.body.is_some());
    let vst_offset_at = if has_bodies {
        let id = w.define_abbrev(Abbrev(vec![AbbrevOp::Literal(13), AbbrevOp::Fixed(32)]));
        record_abbrev(w, id, &[13, 0], None)?.first().copied()
    } else {
        None
    };

    if !num.module_consts.is_empty() {
        write_constants(w, m, &num.module_consts, &num.global_ids, 0);
    }
    write_md_kinds(w, m);
    let md_ids = write_module_metadata(w, m, &num.global_ids);
    write_bundle_tags_and_sync_scopes(w);

    let mut fn_offsets = Vec::new();
    for (fi, f) in m.functions.iter().enumerate() {
        if f.body.is_none() {
            continue;
        }
        let pos = w.bit_pos();
        if !pos.is_multiple_of(32) {
            return Err(WriteError(vec!["function block not word aligned".into()]));
        }
        fn_offsets.push((
            num.global_ids[&Value::Func(crate::ir::FuncId(fi as u32))],
            pos / 32,
        ));
        write_function(w, m, fi, &num, &attr_lists, &md_ids)?;
    }

    if let Some(at) = vst_offset_at {
        let pos = w.bit_pos();
        w.backpatch32(at, (pos / 32) as u32);
        w.enter_block(VALUE_SYMTAB_BLOCK, 4);
        for (id, off) in fn_offsets {
            w.record(3, &[u64::from(id), off as u64]);
        }
        w.exit_block();
    }
    w.exit_block();
    Ok(())
}

fn write_types(w: &mut BitWriter, m: &Module) {
    w.enter_block(TYPE_BLOCK, 4);
    w.record(1, &[m.types.len() as u64]);
    for t in &m.types {
        match t {
            Type::Void => w.record(2, &[]),
            Type::Float => w.record(3, &[]),
            Type::Double => w.record(4, &[]),
            Type::Label => w.record(5, &[]),
            Type::Half => w.record(10, &[]),
            Type::Metadata => w.record(16, &[]),
            Type::Int(width) => w.record(7, &[u64::from(*width)]),
            Type::Ptr { pointee, addrspace } => {
                w.record(8, &[u64::from(pointee.0), u64::from(*addrspace)])
            }
            Type::Array { len, elem } => w.record(11, &[*len, u64::from(elem.0)]),
            Type::Vector { len, elem } => w.record(12, &[u64::from(*len), u64::from(elem.0)]),
            Type::Struct {
                name,
                packed,
                elems,
            } => {
                let mut ops = vec![u64::from(*packed)];
                ops.extend(elems.iter().map(|e| u64::from(e.0)));
                match name {
                    Some(n) => {
                        w.record(19, &str_ops(n.as_bytes()));
                        w.record(20, &ops);
                    }
                    None => w.record(18, &ops),
                }
            }
            Type::Function {
                ret,
                params,
                vararg,
            } => {
                let mut ops = vec![u64::from(*vararg), u64::from(ret.0)];
                ops.extend(params.iter().map(|p| u64::from(p.0)));
                w.record(21, &ops);
            }
            Type::Opaque(n) => {
                w.record(19, &str_ops(n.as_bytes()));
                w.record(6, &[0]);
            }
        }
    }
    w.exit_block();
}

/// Attribute groups are (slot index, set) pairs; attribute lists are sequences of group IDs.
/// Returns the list table (1-based IDs in records, 0 = no attributes).
fn write_attributes(w: &mut BitWriter, m: &Module) -> Vec<AttrList> {
    let mut lists: Vec<AttrList> = Vec::new();
    let mut add = |l: &AttrList| {
        let l = l.normalized();
        if !l.is_empty() && !lists.contains(&l) {
            lists.push(l);
        }
    };
    for f in &m.functions {
        add(&f.attrs);
        if let Some(b) = &f.body {
            for d in &b.insts {
                if let Inst::Call { attrs, .. } = &d.inst {
                    add(attrs);
                }
            }
        }
    }
    if lists.is_empty() {
        return lists;
    }
    let mut groups: Vec<(u64, AttrSet)> = Vec::new();
    let mut list_groups: Vec<Vec<u64>> = Vec::new();
    for l in &lists {
        let mut ids = Vec::new();
        let mut slots: Vec<(u64, &AttrSet)> = Vec::new();
        if !l.ret.is_empty() {
            slots.push((0, &l.ret));
        }
        for (i, p) in l.params.iter().enumerate() {
            if !p.is_empty() {
                slots.push((i as u64 + 1, p));
            }
        }
        if !l.func.is_empty() {
            slots.push((0xffff_ffff, &l.func));
        }
        for (idx, set) in slots {
            let key = (idx, set.clone());
            let gid = match groups.iter().position(|g| *g == key) {
                Some(p) => p as u64 + 1,
                None => {
                    groups.push(key);
                    groups.len() as u64
                }
            };
            ids.push(gid);
        }
        list_groups.push(ids);
    }
    w.enter_block(PARAMATTR_GROUP_BLOCK, 3);
    for (gi, (idx, set)) in groups.iter().enumerate() {
        let mut rec = vec![gi as u64 + 1, *idx];
        for a in set.attrs() {
            match a {
                Attr::Enum(e) => rec.extend_from_slice(&[0, e.code()]),
                Attr::Int(k, v) => rec.extend_from_slice(&[1, k.code(), *v]),
                Attr::Str(k, v) if v.is_empty() => {
                    rec.push(3);
                    rec.extend(str_ops(k.as_bytes()));
                    rec.push(0);
                }
                Attr::Str(k, v) => {
                    rec.push(4);
                    rec.extend(str_ops(k.as_bytes()));
                    rec.push(0);
                    rec.extend(str_ops(v.as_bytes()));
                    rec.push(0);
                }
            }
        }
        w.record(3, &rec);
    }
    w.exit_block();
    w.enter_block(PARAMATTR_BLOCK, 3);
    for ids in &list_groups {
        w.record(2, ids);
    }
    w.exit_block();
    lists
}

fn attr_list_id(lists: &[AttrList], l: &AttrList) -> u64 {
    let l = l.normalized();
    if l.is_empty() {
        return 0;
    }
    lists
        .iter()
        .position(|x| *x == l)
        .map_or(0, |p| p as u64 + 1)
}

/// A constants block. "base" is the value ID of the first constant written.
fn write_constants(
    w: &mut BitWriter,
    m: &Module,
    consts: &[ConstId],
    ids: &HashMap<Value, u32>,
    _base: u32,
) {
    w.enter_block(CONSTANTS_BLOCK, 4);
    let mut cur_ty: Option<TypeId> = None;
    for &c in consts {
        let Some(k) = m.consts.get(c.0 as usize) else {
            continue;
        };
        let ty = k.ty();
        if cur_ty != Some(ty) {
            w.record(1, &[u64::from(ty.0)]);
            cur_ty = Some(ty);
        }
        match k {
            Const::Null(_) => w.record(2, &[]),
            Const::Undef(_) => w.record(3, &[]),
            Const::Poison(_) => w.record(26, &[]),
            Const::Int { bits: 0, .. } => w.record(2, &[]),
            Const::Float { bits: 0, .. } => w.record(2, &[]),
            Const::Int { bits, .. } => {
                let width = match m.type_of(ty) {
                    Type::Int(width) => *width,
                    _ => 64,
                };
                w.record(4, &[signed_vbr(sext(*bits, width))]);
            }
            Const::Float { bits, .. } => w.record(6, &[*bits]),
            Const::Aggregate { elems, .. } => {
                let data_elem = match m.type_of(ty) {
                    Type::Vector { elem, .. } | Type::Array { elem, .. } => Some(*elem),
                    _ => None,
                };
                let simple = data_elem.is_some_and(|e| {
                    matches!(
                        m.type_of(e),
                        Type::Int(8 | 16 | 32 | 64) | Type::Half | Type::Float | Type::Double
                    )
                }) && elems.iter().all(|e| {
                    matches!(
                        m.consts.get(e.0 as usize),
                        Some(Const::Int { .. } | Const::Float { .. })
                    )
                });
                if simple {
                    let raw: Vec<u64> = elems
                        .iter()
                        .map(|e| match m.consts.get(e.0 as usize) {
                            Some(Const::Int { bits, .. } | Const::Float { bits, .. }) => *bits,
                            _ => 0,
                        })
                        .collect();
                    w.record(22, &raw);
                } else {
                    let ops: Vec<u64> = elems
                        .iter()
                        .map(|e| u64::from(ids.get(&Value::Const(*e)).copied().unwrap_or(0)))
                        .collect();
                    w.record(7, &ops);
                }
            }
        }
    }
    w.exit_block();
}

pub(crate) fn sext(bits: u64, width: u32) -> i64 {
    if width >= 64 || width == 0 {
        return bits as i64;
    }
    let shift = 64 - width;
    ((bits << shift) as i64) >> shift
}

fn write_md_kinds(w: &mut BitWriter, m: &Module) {
    w.enter_block(METADATA_KIND_BLOCK, 3);
    let ids = md_kind_ids(m);
    let custom = m
        .md_kinds
        .iter()
        .zip(&ids)
        .filter(|(_, id)| **id as usize >= FIXED_MD_KINDS.len());
    for (i, k) in FIXED_MD_KINDS
        .iter()
        .enumerate()
        .map(|(i, k)| (i as u64, *k))
        .chain(custom.map(|(k, id)| (*id, k.as_str())))
    {
        let mut rec = vec![i];
        rec.extend(str_ops(k.as_bytes()));
        w.record(6, &rec);
    }
    w.exit_block();
}

/// Metadata reachable from named metadata and instruction attachments, numbered strings first,
/// then values, then nodes (operands before users where the graph allows).
pub(crate) fn metadata_order(m: &Module) -> Vec<MdId> {
    let mut roots: Vec<MdId> = m
        .named_md
        .iter()
        .flat_map(|(_, l)| l.iter().copied())
        .collect();
    for f in &m.functions {
        if let Some(b) = &f.body {
            for d in &b.insts {
                roots.extend(d.md.iter().map(|(_, n)| *n));
            }
        }
    }
    let mut seen = vec![false; m.md.len()];
    let mut post = Vec::new();
    for r in roots {
        visit_md(m, r, &mut seen, &mut post);
    }
    let rank = |id: &MdId| match m.md.get(id.0 as usize) {
        Some(Md::String(_)) => 0,
        Some(Md::Value(_)) => 1,
        _ => 2,
    };
    let mut out: Vec<MdId> = post.clone();
    out.sort_by_key(rank);
    out
}

fn visit_md(m: &Module, id: MdId, seen: &mut [bool], out: &mut Vec<MdId>) {
    // iterative post-order: metadata graphs from guest-sized shaders can be deep
    let mut stack = vec![(id, false)];
    while let Some((n, expanded)) = stack.pop() {
        let Some(s) = seen.get(n.0 as usize) else {
            continue;
        };
        if expanded {
            out.push(n);
            continue;
        }
        if *s {
            continue;
        }
        seen[n.0 as usize] = true;
        stack.push((n, true));
        if let Some(Md::Node { ops, .. }) = m.md.get(n.0 as usize) {
            for op in ops.iter().rev().flatten() {
                if !seen.get(op.0 as usize).copied().unwrap_or(true) {
                    stack.push((*op, false));
                }
            }
        }
    }
}

fn write_module_metadata(
    w: &mut BitWriter,
    m: &Module,
    ids: &HashMap<Value, u32>,
) -> HashMap<MdId, u64> {
    let order = metadata_order(m);
    let mut md_ids = HashMap::new();
    for (i, id) in order.iter().enumerate() {
        md_ids.insert(*id, i as u64);
    }
    if order.is_empty() && m.named_md.is_empty() {
        return md_ids;
    }
    w.enter_block(METADATA_BLOCK, 3);
    let strings: Vec<&[u8]> = order
        .iter()
        .filter_map(|id| match m.md.get(id.0 as usize) {
            Some(Md::String(s)) => Some(s.as_slice()),
            _ => None,
        })
        .collect();
    if !strings.is_empty() {
        let mut lens = BitWriter::new();
        for s in &strings {
            lens.emit_vbr(s.len() as u64, 6);
        }
        let mut blob = lens.finish();
        let offset = blob.len() as u64;
        for s in &strings {
            blob.extend_from_slice(s);
        }
        let id = w.define_abbrev(Abbrev(vec![
            AbbrevOp::Literal(35),
            AbbrevOp::Vbr(6),
            AbbrevOp::Vbr(6),
            AbbrevOp::Blob,
        ]));
        // shape is fixed above, so this cannot fail
        let _ = w.record_abbrev(id, &[35, strings.len() as u64, offset], Some(&blob));
    }
    for id in &order {
        match m.md.get(id.0 as usize) {
            Some(Md::Value(v)) => {
                let ty = value_type_static(m, *v);
                w.record(
                    2,
                    &[u64::from(ty), u64::from(ids.get(v).copied().unwrap_or(0))],
                );
            }
            Some(Md::Node { ops, distinct, .. }) => {
                let rec: Vec<u64> = ops
                    .iter()
                    .map(|o| o.and_then(|o| md_ids.get(&o)).map_or(0, |i| i + 1))
                    .collect();
                w.record(if *distinct { 5 } else { 3 }, &rec);
            }
            _ => {}
        }
    }
    for (name, list) in &m.named_md {
        w.record(4, &str_ops(name.as_bytes()));
        let rec: Vec<u64> = list
            .iter()
            .map(|n| md_ids.get(n).copied().unwrap_or(0))
            .collect();
        w.record(10, &rec);
    }
    w.exit_block();
    md_ids
}

/// Type ID of a module-level value without mutating the module (pointer types of globals and
/// functions must already be interned; the AIR layer and the builder intern them on use).
fn value_type_static(m: &Module, v: Value) -> u32 {
    let find_ptr = |pointee: TypeId, addrspace: u32| {
        m.types
            .iter()
            .position(|t| *t == Type::Ptr { pointee, addrspace })
            .map_or(0, |p| p as u32)
    };
    match v {
        Value::Const(c) => m.consts.get(c.0 as usize).map_or(0, |k| k.ty().0),
        Value::Global(g) => m
            .globals
            .get(g.0 as usize)
            .map_or(0, |g| find_ptr(g.ty, g.addrspace)),
        Value::Func(f) => m
            .functions
            .get(f.0 as usize)
            .map_or(0, |f| find_ptr(f.ty, 0)),
        Value::Arg(_) | Value::Inst(_) => 0,
    }
}

fn write_bundle_tags_and_sync_scopes(w: &mut BitWriter) {
    w.enter_block(OPERAND_BUNDLE_TAGS_BLOCK, 3);
    for t in BUNDLE_TAGS {
        w.record(1, &str_ops(t.as_bytes()));
    }
    w.exit_block();
    w.enter_block(SYNC_SCOPE_NAMES_BLOCK, 2);
    w.record(1, &str_ops(b"singlethread"));
    w.record(1, &[]);
    w.exit_block();
}

/// Function-local constants: every constant an instruction uses that is not a module constant.
fn collect_function_consts(m: &Module, fi: usize, module: &HashMap<Value, u32>) -> Vec<ConstId> {
    let mut seen = vec![false; m.consts.len()];
    for v in module.keys() {
        if let Value::Const(c) = v
            && let Some(s) = seen.get_mut(c.0 as usize)
        {
            *s = true;
        }
    }
    let mut out = Vec::new();
    if let Some(b) = m.functions.get(fi).and_then(|f| f.body.as_ref()) {
        for blk in &b.blocks {
            for i in &blk.insts {
                let Some(d) = b.insts.get(i.0 as usize) else {
                    continue;
                };
                for op in d.inst.operands() {
                    if let Value::Const(c) = op {
                        visit_const(m, c, &mut seen, &mut out);
                    }
                }
            }
        }
    }
    out
}

fn write_function(
    w: &mut BitWriter,
    m: &Module,
    fi: usize,
    num: &Numbering,
    attr_lists: &[AttrList],
    md_ids: &HashMap<MdId, u64>,
) -> Result<(), WriteError> {
    let f = &m.functions[fi];
    let Some(body) = &f.body else { return Ok(()) };
    let fid = crate::ir::FuncId(fi as u32);
    w.enter_block(FUNCTION_BLOCK, 4);
    w.record(1, &[body.blocks.len() as u64]);

    let mut ids: HashMap<Value, u32> = num.global_ids.clone();
    let mut next = num.module_value_count;
    for a in 0..body.arg_names.len() {
        ids.insert(Value::Arg(a as u32), next);
        next += 1;
    }
    let local_consts = collect_function_consts(m, fi, &num.global_ids);
    for &c in &local_consts {
        ids.insert(Value::Const(c), next);
        next += 1;
    }
    if !local_consts.is_empty() {
        write_constants(w, m, &local_consts, &ids, 0);
    }
    // instruction value IDs in block order (placement order, not creation order)
    let mut inst_vid: HashMap<u32, u32> = HashMap::new();
    let mut n2 = next;
    for blk in &body.blocks {
        for i in &blk.insts {
            if let Some(d) = body.insts.get(i.0 as usize)
                && !m.is_void(d.ty)
            {
                inst_vid.insert(i.0, n2);
                n2 += 1;
            }
        }
    }
    for (&k, &v) in &inst_vid {
        ids.insert(Value::Inst(crate::ir::InstId(k)), v);
    }
    let ty_id = |v: Value| -> u64 {
        match v {
            Value::Arg(a) => m
                .fn_signature(fid)
                .and_then(|s| s.1.get(a as usize).map(|t| u64::from(t.0)))
                .unwrap_or(0),
            Value::Inst(i) => body
                .insts
                .get(i.0 as usize)
                .map_or(0, |d| u64::from(d.ty.0)),
            other => u64::from(value_type_static(m, other)),
        }
    };

    let mut inst_id = next;
    let mut attachments: Vec<(u64, &[(u32, MdId)])> = Vec::new();
    let mut inst_index = 0u64;
    for blk in &body.blocks {
        for i in &blk.insts {
            let Some(d) = body.insts.get(i.0 as usize) else {
                continue;
            };
            let vid = |v: Value| ids.get(&v).copied().unwrap_or(0);
            let rel = |v: Value| u64::from(inst_id.wrapping_sub(vid(v)));
            let push_vt = |rec: &mut Vec<u64>, v: Value| {
                rec.push(rel(v));
                if vid(v) >= inst_id {
                    rec.push(ty_id(v));
                }
            };
            let mut rec: Vec<u64> = Vec::new();
            let code: u32 = match &d.inst {
                Inst::Bin {
                    op,
                    lhs,
                    rhs,
                    flags,
                } => {
                    push_vt(&mut rec, *lhs);
                    rec.push(rel(*rhs));
                    rec.push(op.code());
                    if *flags != 0 {
                        rec.push(u64::from(*flags));
                    }
                    2
                }
                Inst::FNeg { val, fmf } => {
                    push_vt(&mut rec, *val);
                    rec.push(0);
                    if fmf.0 != 0 {
                        rec.push(u64::from(fmf.0));
                    }
                    56
                }
                Inst::Cast { op, val, to } => {
                    push_vt(&mut rec, *val);
                    rec.push(u64::from(to.0));
                    rec.push(op.code());
                    3
                }
                Inst::ICmp { pred, lhs, rhs } => {
                    push_vt(&mut rec, *lhs);
                    rec.push(rel(*rhs));
                    rec.push(pred.code());
                    28
                }
                Inst::FCmp {
                    pred,
                    lhs,
                    rhs,
                    fmf,
                } => {
                    push_vt(&mut rec, *lhs);
                    rec.push(rel(*rhs));
                    rec.push(pred.code());
                    if fmf.0 != 0 {
                        rec.push(u64::from(fmf.0));
                    }
                    28
                }
                Inst::Select { cond, t, f } => {
                    push_vt(&mut rec, *t);
                    rec.push(rel(*f));
                    push_vt(&mut rec, *cond);
                    29
                }
                Inst::Phi { incoming } => {
                    rec.push(u64::from(d.ty.0));
                    for (v, b) in incoming {
                        let diff = i64::from(inst_id as i32) - i64::from(vid(*v) as i32);
                        rec.push(signed_vbr(diff));
                        rec.push(u64::from(b.0));
                    }
                    16
                }
                Inst::Alloca { ty, count, align } => {
                    let a = encode_align(Some(*align));
                    rec.extend_from_slice(&[
                        u64::from(ty.0),
                        ty_id(*count),
                        u64::from(vid(*count)),
                        (a & 31) | (1 << 6) | ((a >> 5) << 8),
                    ]);
                    19
                }
                Inst::Load {
                    ptr,
                    align,
                    volatile,
                } => {
                    push_vt(&mut rec, *ptr);
                    rec.push(u64::from(d.ty.0));
                    rec.push(encode_align(Some(*align)));
                    rec.push(u64::from(*volatile));
                    20
                }
                Inst::Store {
                    val,
                    ptr,
                    align,
                    volatile,
                } => {
                    push_vt(&mut rec, *ptr);
                    push_vt(&mut rec, *val);
                    rec.push(encode_align(Some(*align)));
                    rec.push(u64::from(*volatile));
                    44
                }
                Inst::Gep {
                    inbounds,
                    source,
                    base,
                    indices,
                } => {
                    rec.push(u64::from(*inbounds));
                    rec.push(u64::from(source.0));
                    push_vt(&mut rec, *base);
                    for ix in indices {
                        push_vt(&mut rec, *ix);
                    }
                    43
                }
                Inst::Call {
                    callee,
                    args,
                    attrs,
                    fmf,
                    tail,
                } => {
                    rec.push(attr_list_id(attr_lists, attrs));
                    let fmf_bit = u64::from(fmf.0 != 0) << 17;
                    rec.push(u64::from(*tail) | (1 << 15) | fmf_bit);
                    if fmf.0 != 0 {
                        rec.push(u64::from(fmf.0));
                    }
                    let fnty = m.functions.get(callee.0 as usize).map_or(0, |f| f.ty.0);
                    rec.push(u64::from(fnty));
                    push_vt(&mut rec, Value::Func(*callee));
                    let nfixed = m.fn_signature(*callee).map_or(0, |s| s.1.len());
                    for (k, a) in args.iter().enumerate() {
                        if k < nfixed {
                            rec.push(rel(*a));
                        } else {
                            push_vt(&mut rec, *a);
                        }
                    }
                    34
                }
                Inst::ExtractElement { vec, idx } => {
                    push_vt(&mut rec, *vec);
                    push_vt(&mut rec, *idx);
                    6
                }
                Inst::InsertElement { vec, val, idx } => {
                    push_vt(&mut rec, *vec);
                    rec.push(rel(*val));
                    push_vt(&mut rec, *idx);
                    7
                }
                Inst::ShuffleVector { a, b, mask } => {
                    push_vt(&mut rec, *a);
                    rec.push(rel(*b));
                    rec.push(rel(Value::Const(*mask)));
                    8
                }
                Inst::ExtractValue { agg, idx } => {
                    push_vt(&mut rec, *agg);
                    rec.extend(idx.iter().map(|&i| u64::from(i)));
                    26
                }
                Inst::InsertValue { agg, val, idx } => {
                    push_vt(&mut rec, *agg);
                    push_vt(&mut rec, *val);
                    rec.extend(idx.iter().map(|&i| u64::from(i)));
                    27
                }
                Inst::Br(b) => {
                    rec.push(u64::from(b.0));
                    11
                }
                Inst::CondBr { cond, t, f } => {
                    rec.extend_from_slice(&[u64::from(t.0), u64::from(f.0), rel(*cond)]);
                    11
                }
                Inst::Switch {
                    cond,
                    default,
                    cases,
                } => {
                    rec.push(ty_id(*cond));
                    rec.push(rel(*cond));
                    rec.push(u64::from(default.0));
                    for (c, b) in cases {
                        rec.push(u64::from(vid(Value::Const(*c))));
                        rec.push(u64::from(b.0));
                    }
                    12
                }
                Inst::Ret(v) => {
                    if let Some(v) = v {
                        push_vt(&mut rec, *v);
                    }
                    10
                }
                Inst::Unreachable => 15,
            };
            w.record(code, &rec);
            if !d.md.is_empty() {
                attachments.push((inst_index, &d.md));
            }
            inst_index += 1;
            if !m.is_void(d.ty) {
                inst_id += 1;
            }
        }
    }

    // function-local value symbol table: argument, block and instruction names
    let mut vst: Vec<(u32, u64, &str)> = Vec::new();
    for (a, n) in body.arg_names.iter().enumerate() {
        if let Some(n) = n {
            vst.push((1, u64::from(ids[&Value::Arg(a as u32)]), n));
        }
    }
    for (bi, b) in body.blocks.iter().enumerate() {
        if let Some(n) = &b.name {
            vst.push((2, bi as u64, n));
        }
    }
    for (k, d) in body.insts.iter().enumerate() {
        if let (Some(n), Some(v)) = (&d.name, inst_vid.get(&(k as u32))) {
            vst.push((1, u64::from(*v), n));
        }
    }
    if !vst.is_empty() {
        w.enter_block(VALUE_SYMTAB_BLOCK, 4);
        for (code, id, name) in vst {
            let mut rec = vec![id];
            rec.extend(str_ops(name.as_bytes()));
            w.record(code, &rec);
        }
        w.exit_block();
    }
    if !attachments.is_empty() {
        w.enter_block(METADATA_ATTACHMENT_BLOCK, 3);
        let kind_ids = md_kind_ids(m);
        for (idx, mds) in attachments {
            let mut rec = vec![idx];
            for (k, n) in mds {
                rec.push(kind_ids.get(*k as usize).copied().unwrap_or(0));
                rec.push(md_ids.get(n).copied().unwrap_or(0));
            }
            w.record(11, &rec);
        }
        w.exit_block();
    }
    w.exit_block();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_extension() {
        assert_eq!(sext(1, 1), -1);
        assert_eq!(sext(0xff, 8), -1);
        assert_eq!(sext(0x7f, 8), 127);
        assert_eq!(sext(u64::MAX, 64), -1);
    }

    #[test]
    fn darwin_wrapper_layout() {
        let w = darwin_wrap(&[1, 2, 3, 4]);
        assert_eq!(w.len(), 32);
        assert_eq!(&w[0..4], &0x0b17_c0de_u32.to_le_bytes());
        assert_eq!(u32::from_le_bytes(w[8..12].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(w[12..16].try_into().unwrap()), 4);
        assert_eq!(&w[16..20], &[0xff; 4]);
        assert_eq!(&w[20..24], &[1, 2, 3, 4]);
    }
}
