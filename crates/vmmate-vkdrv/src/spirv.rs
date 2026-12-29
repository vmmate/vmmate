//! SPIR-V summaries for the provoking-vertex proof (docs/designs/gl43-plan.md §5.1a points 3 and 4).
//!
//! A vertex entry point's summary says, per output location and for the built-in outputs that the
//! provoking vertex selects (`Layer`, `ViewportIndex`, ...), which sources the value may depend on: vertex
//! input locations (a mask the pipeline check combines with its binding rates) or anything that can differ
//! between the vertices of one primitive. A fragment entry point's summary lists its flat input locations
//! and whether it reads barycentrics or per-vertex inputs. The analysis is a conservative, flow-insensitive
//! taint fixpoint over the whole module: unknown instructions, memory the shader writes, and branches on a
//! per-vertex value make results per-vertex, never the other way round.

use std::collections::HashMap;

use crate::vk::SPIRV_OPS;

pub(crate) const MAGIC: u32 = 0x0723_0203;
/// Words a module may have (256 MiB of code).
pub(crate) const MAX_WORDS: usize = 64 << 20;
const MAX_PASSES: usize = 256;
const MAX_TYPE_DEPTH: u32 = 16;

pub(crate) const F_RESULT_TYPE: u8 = 1;
pub(crate) const F_RESULT: u8 = 2;
pub(crate) const F_ATOMIC: u8 = 4;
const F_PURE: u8 = 8;
const F_HARMLESS: u8 = 16;

pub(crate) const OP_ENTRY_POINT: u16 = 15;
pub(crate) const OP_TYPE_BOOL: u16 = 20;
pub(crate) const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_MATRIX: u16 = 24;
pub(crate) const OP_TYPE_ARRAY: u16 = 28;
pub(crate) const OP_TYPE_STRUCT: u16 = 30;
pub(crate) const OP_TYPE_POINTER: u16 = 32;
pub(crate) const OP_CONSTANT: u16 = 43;
pub(crate) const OP_EXT_INST_IMPORT: u16 = 11;
pub(crate) const OP_EXT_INST: u16 = 12;
pub(crate) const OP_FUNCTION: u16 = 54;
pub(crate) const OP_FUNCTION_PARAMETER: u16 = 55;
const OP_FUNCTION_CALL: u16 = 57;
pub(crate) const OP_VARIABLE: u16 = 59;
pub(crate) const OP_LOAD: u16 = 61;
pub(crate) const OP_STORE: u16 = 62;
pub(crate) const OP_COPY_MEMORY: u16 = 63;
pub(crate) const OP_COPY_MEMORY_SIZED: u16 = 64;
pub(crate) const OP_ACCESS_CHAIN: u16 = 65;
pub(crate) const OP_IN_BOUNDS_ACCESS_CHAIN: u16 = 66;
pub(crate) const OP_PTR_ACCESS_CHAIN: u16 = 67;
pub(crate) const OP_IN_BOUNDS_PTR_ACCESS_CHAIN: u16 = 70;
pub(crate) const OP_DECORATE: u16 = 71;
pub(crate) const OP_MEMBER_DECORATE: u16 = 72;
pub(crate) const OP_PHI: u16 = 245;
pub(crate) const OP_BRANCH_CONDITIONAL: u16 = 250;
pub(crate) const OP_SWITCH: u16 = 251;
pub(crate) const OP_RETURN_VALUE: u16 = 254;

/// GLSL.std.450 instructions that write through their last operand (a pointer).
pub(crate) const GLSL_MODF: u32 = 35;
pub(crate) const GLSL_FREXP: u32 = 51;

pub(crate) const DEC_BLOCK: u32 = 2;
pub(crate) const DEC_BUILT_IN: u32 = 11;
const DEC_FLAT: u32 = 14;
const DEC_LOCATION: u32 = 30;
const DEC_PER_VERTEX_KHR: u32 = 5285;

const BI_POSITION: u32 = 0;
const BI_POINT_SIZE: u32 = 1;
const BI_CLIP_DISTANCE: u32 = 3;
const BI_CULL_DISTANCE: u32 = 4;
const BI_INSTANCE_ID: u32 = 6;
const BI_INSTANCE_INDEX: u32 = 43;
const BI_BASE_VERTEX: u32 = 4424;
const BI_BASE_INSTANCE: u32 = 4425;
const BI_DRAW_INDEX: u32 = 4426;
const BI_DEVICE_INDEX: u32 = 4438;
const BI_VIEW_INDEX: u32 = 4440;
const BI_BARY_COORD_KHR: u32 = 5286;
const BI_BARY_COORD_NO_PERSP_KHR: u32 = 5287;

pub(crate) const SC_INPUT: u32 = 1;
pub(crate) const SC_UNIFORM: u32 = 2;
pub(crate) const SC_OUTPUT: u32 = 3;
const SC_PRIVATE: u32 = 6;
pub(crate) const SC_FUNCTION: u32 = 7;
pub(crate) const SC_PUSH_CONSTANT: u32 = 9;

pub const MODEL_VERTEX: u32 = 0;
pub const MODEL_FRAGMENT: u32 = 4;

/// What a value may depend on: vertex input locations, or something else that differs per vertex.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Taint {
    pub attrs: u64,
    pub per_vertex: bool,
}

impl Taint {
    pub const NONE: Taint = Taint {
        attrs: 0,
        per_vertex: false,
    };
    pub const PER_VERTEX: Taint = Taint {
        attrs: 0,
        per_vertex: true,
    };

    fn or(self, o: Taint) -> Taint {
        Taint {
            attrs: self.attrs | o.attrs,
            per_vertex: self.per_vertex | o.per_vertex,
        }
    }
    /// Per-primitive when only the per-instance input locations in `instance` feed it.
    pub fn per_primitive(self, instance: u64) -> bool {
        !self.per_vertex && self.attrs & !instance == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VertexOut {
    /// Output location -> its taint (locations nothing writes are absent).
    pub locs: Vec<(u32, Taint)>,
    /// The union over every built-in output other than Position, PointSize, ClipDistance, CullDistance.
    pub builtins: Taint,
    /// Why some output could not be placed (no location, a location of 64 or more, an unsized type).
    pub unplaced: Option<String>,
}

impl VertexOut {
    pub fn at(&self, loc: u32) -> Taint {
        self.locs
            .iter()
            .filter(|(l, _)| *l == loc)
            .fold(Taint::NONE, |a, (_, t)| a.or(*t))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragIn {
    /// Flat input locations (bit n = location n).
    pub flat: u64,
    /// Why the fragment shader can see the provoking vertex in another way (barycentrics, per-vertex inputs).
    pub unprovable: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Info {
    Vertex(VertexOut),
    Fragment(FragIn),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub model: u32,
    pub name: Vec<u8>,
    pub info: Info,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub entries: Vec<Entry>,
}

impl Module {
    pub fn entry(&self, model: u32, name: &[u8]) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.model == model && e.name == name)
    }
}

/// 64-bit FNV-1a of the code: the name the log lines give a module.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub(crate) fn op_flags(op: u16) -> Option<u8> {
    SPIRV_OPS
        .binary_search_by_key(&op, |e| e.0)
        .ok()
        .map(|i| SPIRV_OPS[i].1)
}

#[derive(Clone, Debug)]
enum Type {
    Scalar { wide: bool },
    Vector { comp: u32, n: u32 },
    Matrix { col: u32, n: u32 },
    Array { elem: u32, len: u32 },
    Struct(Vec<u32>),
    Pointer { pointee: u32 },
    Other,
}

struct Ins {
    op: u16,
    at: usize,
    len: usize,
}

/// A memory cell: a variable, or one member of a struct variable.
type Cell = (u32, Option<u32>);

/// An `OpExtInstImport`'s set, as the analysis treats it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtSet {
    /// GLSL.std.450: functions of their operands, except that Modf and Frexp also store.
    Glsl,
    /// NonSemantic.*: no effect on the shader by definition (debug info).
    NonSemantic,
    /// Anything else: results per-vertex, and the module writes memory.
    Other,
}

struct Parsed<'a> {
    w: &'a [u32],
    ins: Vec<Ins>,
    types: HashMap<u32, Type>,
    consts: HashMap<u32, u32>,
    vars: HashMap<u32, (u32, u32)>,
    decs: HashMap<u32, Vec<(u32, u32)>>,
    mdecs: HashMap<(u32, u32), Vec<(u32, u32)>>,
    entries: Vec<(u32, u32, Vec<u8>, Vec<u32>)>,
    params: HashMap<u32, Vec<u32>>,
    ext_sets: HashMap<u32, ExtSet>,
}

fn parse(w: &[u32]) -> Result<Parsed<'_>, String> {
    if w.len() < 5 || w[0] != MAGIC {
        return Err("not SPIR-V (magic)".into());
    }
    if w.len() > MAX_WORDS {
        return Err(format!("{} words", w.len()));
    }
    let mut p = Parsed {
        w,
        ins: vec![],
        types: HashMap::new(),
        consts: HashMap::new(),
        vars: HashMap::new(),
        decs: HashMap::new(),
        mdecs: HashMap::new(),
        entries: vec![],
        params: HashMap::new(),
        ext_sets: HashMap::new(),
    };
    let mut at = 5;
    let mut func = None;
    while at < w.len() {
        let len = (w[at] >> 16) as usize;
        let op = (w[at] & 0xffff) as u16;
        if len == 0 || at + len > w.len() {
            return Err(format!(
                "instruction at word {at}: length {len} out of bounds"
            ));
        }
        let flags = op_flags(op).ok_or_else(|| format!("unknown opcode {op} at word {at}"))?;
        let need = 1 + usize::from(flags & F_RESULT_TYPE != 0) + usize::from(flags & F_RESULT != 0);
        if len < need {
            return Err(format!("opcode {op} at word {at}: {len} words"));
        }
        let o = &w[at + 1..at + len];
        match op {
            OP_ENTRY_POINT if o.len() >= 3 => {
                let mut name = vec![];
                let mut k = 2;
                'name: while k < o.len() {
                    for b in o[k].to_le_bytes() {
                        if b == 0 {
                            k += 1;
                            break 'name;
                        }
                        name.push(b);
                    }
                    k += 1;
                }
                p.entries
                    .push((o[0], o[1], name, o[k.min(o.len())..].to_vec()));
            }
            OP_EXT_INST_IMPORT if o.len() >= 2 => {
                let name: Vec<u8> = o[1..]
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .take_while(|&b| b != 0)
                    .collect();
                let set = if name == b"GLSL.std.450" {
                    ExtSet::Glsl
                } else if name.starts_with(b"NonSemantic.") {
                    ExtSet::NonSemantic
                } else {
                    ExtSet::Other
                };
                p.ext_sets.insert(o[0], set);
            }
            OP_TYPE_BOOL => {
                p.types.insert(o[0], Type::Scalar { wide: false });
            }
            OP_TYPE_INT | OP_TYPE_FLOAT if o.len() >= 2 => {
                p.types.insert(o[0], Type::Scalar { wide: o[1] == 64 });
            }
            OP_TYPE_VECTOR if o.len() >= 3 => {
                p.types.insert(
                    o[0],
                    Type::Vector {
                        comp: o[1],
                        n: o[2],
                    },
                );
            }
            OP_TYPE_MATRIX if o.len() >= 3 => {
                p.types.insert(o[0], Type::Matrix { col: o[1], n: o[2] });
            }
            OP_TYPE_ARRAY if o.len() >= 3 => {
                let t = p
                    .consts
                    .get(&o[2])
                    .map_or(Type::Other, |&len| Type::Array { elem: o[1], len });
                p.types.insert(o[0], t);
            }
            OP_TYPE_STRUCT => {
                p.types.insert(o[0], Type::Struct(o[1..].to_vec()));
            }
            OP_TYPE_POINTER if o.len() >= 3 => {
                p.types.insert(o[0], Type::Pointer { pointee: o[2] });
            }
            OP_CONSTANT if o.len() >= 3 => {
                p.consts.insert(o[1], o[2]);
            }
            OP_VARIABLE if o.len() >= 3 => {
                let pointee = match p.types.get(&o[0]) {
                    Some(Type::Pointer { pointee, .. }) => *pointee,
                    _ => 0,
                };
                p.vars.insert(o[1], (o[2], pointee));
            }
            OP_DECORATE if o.len() >= 2 => {
                p.decs
                    .entry(o[0])
                    .or_default()
                    .push((o[1], o.get(2).copied().unwrap_or(0)));
            }
            OP_MEMBER_DECORATE if o.len() >= 3 => {
                p.mdecs
                    .entry((o[0], o[1]))
                    .or_default()
                    .push((o[2], o.get(3).copied().unwrap_or(0)));
            }
            OP_FUNCTION => {
                func = Some(o[1]);
                p.params.entry(o[1]).or_default();
            }
            OP_FUNCTION_PARAMETER => {
                if let Some(f) = func {
                    p.params.entry(f).or_default().push(o[1]);
                }
            }
            _ => {}
        }
        p.ins.push(Ins { op, at, len });
        at += len;
    }
    Ok(p)
}

impl Parsed<'_> {
    fn has_dec(&self, id: u32, dec: u32) -> bool {
        self.decs
            .get(&id)
            .is_some_and(|v| v.iter().any(|d| d.0 == dec))
    }
    fn dec(&self, id: u32, dec: u32) -> Option<u32> {
        self.decs.get(&id)?.iter().find(|d| d.0 == dec).map(|d| d.1)
    }
    fn mdec(&self, s: u32, m: u32, dec: u32) -> Option<u32> {
        self.mdecs
            .get(&(s, m))?
            .iter()
            .find(|d| d.0 == dec)
            .map(|d| d.1)
    }
    /// Locations a value of type `t` takes in a stage interface.
    fn locations(&self, t: u32, depth: u32) -> Option<u32> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        match self.types.get(&t)? {
            Type::Scalar { .. } => Some(1),
            Type::Vector { comp, n } => {
                let wide = matches!(self.types.get(comp), Some(Type::Scalar { wide: true }));
                Some(if wide && *n >= 3 { 2 } else { 1 })
            }
            Type::Matrix { col, n } => self.locations(*col, depth + 1)?.checked_mul(*n),
            Type::Array { elem, len } => self.locations(*elem, depth + 1)?.checked_mul(*len),
            Type::Struct(m) => m
                .iter()
                .try_fold(0u32, |a, &t| a.checked_add(self.locations(t, depth + 1)?)),
            Type::Pointer { .. } | Type::Other => None,
        }
    }
    fn members(&self, t: u32) -> Option<&[u32]> {
        match self.types.get(&t)? {
            Type::Struct(m) => Some(m),
            _ => None,
        }
    }
}

fn builtin_input_taint(b: u32) -> Taint {
    match b {
        BI_INSTANCE_INDEX | BI_INSTANCE_ID | BI_BASE_VERTEX | BI_BASE_INSTANCE | BI_DRAW_INDEX
        | BI_DEVICE_INDEX | BI_VIEW_INDEX => Taint::NONE,
        _ => Taint::PER_VERTEX,
    }
}

fn mask(loc: u32, n: u32) -> Option<u64> {
    let end = loc.checked_add(n)?;
    if end > 64 {
        return None;
    }
    Some((loc..end).fold(0u64, |m, l| m | 1 << l))
}

struct Flow<'p, 'a> {
    p: &'p Parsed<'a>,
    val: HashMap<u32, Taint>,
    cells: HashMap<u32, Vec<Cell>>,
    content: HashMap<Cell, Taint>,
    members: HashMap<u32, Vec<u32>>,
    ret: HashMap<u32, Taint>,
    ctrl: Taint,
    writes_memory: bool,
    changed: bool,
}

impl Flow<'_, '_> {
    fn v(&self, id: u32) -> Taint {
        self.val.get(&id).copied().unwrap_or_default()
    }
    fn set(&mut self, id: u32, t: Taint) {
        let e = self.val.entry(id).or_default();
        let n = e.or(t);
        if n != *e {
            *e = n;
            self.changed = true;
        }
    }
    fn add_cells(&mut self, id: u32, add: &[Cell]) {
        let e = self.cells.entry(id).or_default();
        for c in add {
            if !e.contains(c) {
                e.push(*c);
                self.changed = true;
            }
        }
    }
    fn cells_of(&self, id: u32) -> Vec<Cell> {
        self.cells.get(&id).cloned().unwrap_or_default()
    }
    /// Memory another invocation may write while this one runs.
    fn shared(&self, var: u32) -> bool {
        let Some(&(sc, pointee)) = self.p.vars.get(&var) else {
            return true;
        };
        match sc {
            SC_FUNCTION | SC_PRIVATE | SC_OUTPUT | SC_INPUT | SC_PUSH_CONSTANT => false,
            SC_UNIFORM => !self.p.has_dec(pointee, DEC_BLOCK),
            _ => true,
        }
    }
    fn load(&self, c: Cell) -> Taint {
        let mut t = self.content.get(&(c.0, None)).copied().unwrap_or_default();
        match c.1 {
            Some(_) => t = t.or(self.content.get(&c).copied().unwrap_or_default()),
            None => {
                for m in self.members.get(&c.0).into_iter().flatten() {
                    t = t.or(self
                        .content
                        .get(&(c.0, Some(*m)))
                        .copied()
                        .unwrap_or_default());
                }
            }
        }
        if self.writes_memory && self.shared(c.0) {
            t = t.or(Taint::PER_VERTEX);
        }
        t
    }
    fn store(&mut self, c: Cell, t: Taint) {
        if self.shared(c.0) {
            self.mark_writes();
        }
        let e = self.content.entry(c).or_default();
        let n = e.or(t);
        if n != *e {
            *e = n;
            self.changed = true;
        }
    }
    fn mark_writes(&mut self) {
        if !self.writes_memory {
            self.writes_memory = true;
            self.changed = true;
        }
    }
    fn load_ptr(&self, ptr: u32) -> Taint {
        let cells = self.cells.get(&ptr).map_or(&[][..], |v| v.as_slice());
        let mut t = self.v(ptr);
        if cells.is_empty() && self.writes_memory {
            t = t.or(Taint::PER_VERTEX);
        }
        cells.iter().fold(t, |t, c| t.or(self.load(*c)))
    }
    fn store_ptr(&mut self, ptr: u32, t: Taint) {
        let cells = self.cells_of(ptr);
        if cells.is_empty() {
            self.mark_writes();
        }
        for c in cells {
            self.store(c, t);
        }
    }

    fn pass(&mut self) {
        let p = self.p;
        let mut func = 0;
        for i in &p.ins {
            let w = &p.w[i.at..i.at + i.len];
            let flags = op_flags(i.op).unwrap_or(0);
            let ops_from =
                1 + usize::from(flags & F_RESULT_TYPE != 0) + usize::from(flags & F_RESULT != 0);
            let result = if flags & F_RESULT != 0 {
                Some(w[ops_from - 1])
            } else {
                None
            };
            match i.op {
                OP_FUNCTION => func = w[2],
                OP_VARIABLE | OP_FUNCTION_PARAMETER | OP_ENTRY_POINT => {}
                OP_LOAD if w.len() >= 4 => {
                    let t = self.load_ptr(w[3]);
                    self.set(w[2], t);
                }
                OP_STORE if w.len() >= 3 => {
                    let t = self.v(w[2]).or(self.v(w[1])).or(self.ctrl);
                    self.store_ptr(w[1], t);
                }
                OP_COPY_MEMORY | OP_COPY_MEMORY_SIZED if w.len() >= 3 => {
                    let t = w[3..].iter().fold(
                        self.load_ptr(w[2]).or(self.v(w[1])).or(self.ctrl),
                        |t, &x| t.or(self.v(x)),
                    );
                    self.store_ptr(w[1], t);
                }
                OP_ACCESS_CHAIN
                | OP_IN_BOUNDS_ACCESS_CHAIN
                | OP_PTR_ACCESS_CHAIN
                | OP_IN_BOUNDS_PTR_ACCESS_CHAIN
                    if w.len() >= 4 =>
                {
                    let (id, base) = (w[2], w[3]);
                    let t = w[4..].iter().fold(self.v(base), |t, &x| t.or(self.v(x)));
                    self.set(id, t);
                    let member_ok = matches!(i.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN);
                    let first = w.get(4).and_then(|x| p.consts.get(x)).copied();
                    let mut out = vec![];
                    for (var, m) in self.cells_of(base) {
                        let sub = match (m, member_ok, first) {
                            (None, true, Some(k))
                                if p.vars.get(&var).and_then(|v| p.members(v.1)).is_some() =>
                            {
                                Some(k)
                            }
                            _ => m,
                        };
                        if sub.is_some() && m.is_none() {
                            let e = self.members.entry(var).or_default();
                            if !e.contains(&sub.unwrap_or(0)) {
                                e.push(sub.unwrap_or(0));
                                self.changed = true;
                            }
                        }
                        out.push((var, sub));
                    }
                    self.add_cells(id, &out);
                }
                OP_EXT_INST if w.len() >= 5 => {
                    let (id, args) = (w[2], &w[5..]);
                    match p.ext_sets.get(&w[3]) {
                        Some(ExtSet::NonSemantic) => {}
                        Some(ExtSet::Glsl) => {
                            let t = args.iter().fold(Taint::NONE, |t, &x| {
                                let t = t.or(self.v(x));
                                if self.cells_of(x).is_empty() {
                                    t
                                } else {
                                    t.or(self.load_ptr(x))
                                }
                            });
                            self.set(id, t);
                            let writes = matches!(w[4], GLSL_MODF | GLSL_FREXP);
                            for (k, &a) in args.iter().enumerate() {
                                if (writes && k + 1 == args.len()) || !self.cells_of(a).is_empty() {
                                    self.store_ptr(a, t.or(self.ctrl));
                                }
                            }
                        }
                        _ => {
                            self.set(id, Taint::PER_VERTEX);
                            self.mark_writes();
                        }
                    }
                }
                OP_FUNCTION_CALL if w.len() >= 4 => {
                    let (id, f) = (w[2], w[3]);
                    let params = p.params.get(&f).cloned();
                    let mut t = self.ret.get(&f).copied().unwrap_or_default();
                    match params {
                        Some(params) if params.len() == w.len() - 4 => {
                            for (&a, &prm) in w[4..].iter().zip(params.iter()) {
                                let ta = self.v(a);
                                t = t.or(ta);
                                self.set(prm, ta);
                                let c = self.cells_of(a);
                                self.add_cells(prm, &c);
                            }
                        }
                        _ => {
                            t = Taint::PER_VERTEX;
                            self.mark_writes();
                        }
                    }
                    self.set(id, t);
                }
                OP_RETURN_VALUE if w.len() >= 2 => {
                    let t = self.v(w[1]).or(self.ctrl);
                    let e = self.ret.entry(func).or_default();
                    let n = e.or(t);
                    if n != *e {
                        *e = n;
                        self.changed = true;
                    }
                }
                OP_BRANCH_CONDITIONAL | OP_SWITCH if w.len() >= 2 => {
                    let n = self.ctrl.or(self.v(w[1]));
                    if n != self.ctrl {
                        self.ctrl = n;
                        self.changed = true;
                    }
                }
                _ if flags & F_ATOMIC != 0 => {
                    let ptr = if result.is_some() {
                        w.get(ops_from)
                    } else {
                        w.get(1)
                    };
                    if let Some(&ptr) = ptr {
                        self.store_ptr(ptr, Taint::PER_VERTEX);
                    }
                    self.mark_writes();
                    if let Some(id) = result {
                        self.set(id, Taint::PER_VERTEX);
                    }
                }
                _ => match result {
                    Some(id) if flags & F_PURE != 0 => {
                        let mut t = w[ops_from..]
                            .iter()
                            .fold(Taint::NONE, |t, &x| t.or(self.v(x)));
                        if i.op == OP_PHI {
                            t = t.or(self.ctrl);
                        }
                        self.set(id, t);
                        let mut c = vec![];
                        for &x in &w[ops_from..] {
                            c.extend(self.cells_of(x));
                        }
                        if !c.is_empty() {
                            self.add_cells(id, &c);
                        }
                    }
                    Some(id) => {
                        self.set(id, Taint::PER_VERTEX);
                        self.mark_writes();
                    }
                    None if flags & (F_HARMLESS | F_PURE) != 0 => {}
                    None => self.mark_writes(),
                },
            }
        }
    }
}

/// The summary of a module, or why it has none (then it proves nothing).
pub fn summarize(words: &[u32]) -> Result<Module, String> {
    let p = parse(words)?;
    let mut f = Flow {
        p: &p,
        val: HashMap::new(),
        cells: HashMap::new(),
        content: HashMap::new(),
        members: HashMap::new(),
        ret: HashMap::new(),
        ctrl: Taint::NONE,
        writes_memory: false,
        changed: false,
    };
    for (&var, &(sc, pointee)) in &p.vars {
        f.cells.insert(var, vec![(var, None)]);
        if sc != SC_INPUT {
            continue;
        }
        let mut t = Taint::NONE;
        let mut placed = false;
        if let Some(b) = p.dec(var, DEC_BUILT_IN) {
            t = t.or(builtin_input_taint(b));
            placed = true;
        }
        if let Some(loc) = p.dec(var, DEC_LOCATION) {
            placed = true;
            match p.locations(pointee, 0).and_then(|n| mask(loc, n)) {
                Some(m) => t.attrs |= m,
                None => t = t.or(Taint::PER_VERTEX),
            }
        }
        if let Some(m) = p.members(pointee) {
            for i in 0..m.len() as u32 {
                if let Some(b) = p.mdec(pointee, i, DEC_BUILT_IN) {
                    t = t.or(builtin_input_taint(b));
                    placed = true;
                }
            }
        }
        if !placed {
            t = Taint::PER_VERTEX;
        }
        f.content.insert((var, None), t);
    }
    for _ in 0..MAX_PASSES {
        f.changed = false;
        f.pass();
        if !f.changed {
            return Ok(Module {
                entries: p.entries.iter().map(|e| entry(&p, &f, e)).collect(),
            });
        }
    }
    Err(format!(
        "the analysis did not settle in {MAX_PASSES} passes"
    ))
}

fn entry(
    p: &Parsed<'_>,
    f: &Flow<'_, '_>,
    (model, _func, name, iface): &(u32, u32, Vec<u8>, Vec<u32>),
) -> Entry {
    let info = match *model {
        MODEL_VERTEX => Info::Vertex(vertex_out(p, f, iface)),
        MODEL_FRAGMENT => Info::Fragment(frag_in(p, iface)),
        _ => Info::Other,
    };
    Entry {
        model: *model,
        name: name.clone(),
        info,
    }
}

fn vertex_out(p: &Parsed<'_>, f: &Flow<'_, '_>, iface: &[u32]) -> VertexOut {
    let mut out = VertexOut {
        locs: vec![],
        builtins: Taint::NONE,
        unplaced: None,
    };
    let ignored = |b: u32| {
        matches!(
            b,
            BI_POSITION | BI_POINT_SIZE | BI_CLIP_DISTANCE | BI_CULL_DISTANCE
        )
    };
    let place =
        |out: &mut VertexOut, loc: u32, ty: u32, t: Taint, what: &str| match p.locations(ty, 0) {
            Some(n) if loc.checked_add(n).is_some_and(|e| e <= 64) => {
                for l in loc..loc + n {
                    out.locs.push((l, t));
                }
            }
            _ => {
                out.unplaced = Some(format!(
                    "{what} at location {loc} (64 or more, or of unknown size)"
                ))
            }
        };
    for &var in iface {
        let Some(&(sc, pointee)) = p.vars.get(&var) else {
            continue;
        };
        if sc != SC_OUTPUT {
            continue;
        }
        let whole = f.load((var, None));
        if let Some(b) = p.dec(var, DEC_BUILT_IN) {
            if !ignored(b) {
                out.builtins = out.builtins.or(whole);
            }
            continue;
        }
        let var_loc = p.dec(var, DEC_LOCATION);
        match p.members(pointee) {
            Some(members) => {
                let mut next = var_loc;
                let mut any = false;
                for (i, &mt) in members.iter().enumerate() {
                    let i = i as u32;
                    let t = f.load((var, Some(i)));
                    if let Some(b) = p.mdec(pointee, i, DEC_BUILT_IN) {
                        any = true;
                        if !ignored(b) {
                            out.builtins = out.builtins.or(t);
                        }
                        continue;
                    }
                    let loc = p.mdec(pointee, i, DEC_LOCATION).or(next);
                    match loc {
                        Some(loc) => {
                            any = true;
                            place(&mut out, loc, mt, t, "an output block member");
                            next = p.locations(mt, 0).and_then(|n| loc.checked_add(n));
                        }
                        None => {
                            out.unplaced = Some("an output block member without a location".into())
                        }
                    }
                }
                if !any && members.is_empty() {
                    out.unplaced = Some("an empty output block".into());
                }
            }
            None => match var_loc {
                Some(loc) => place(&mut out, loc, pointee, whole, "an output"),
                None => out.unplaced = Some("an output without a location or built-in".into()),
            },
        }
    }
    out
}

fn frag_in(p: &Parsed<'_>, iface: &[u32]) -> FragIn {
    let mut r = FragIn {
        flat: 0,
        unprovable: None,
    };
    let flat_at = |r: &mut FragIn, loc: Option<u32>, ty: u32| match loc
        .and_then(|l| p.locations(ty, 0).and_then(|n| mask(l, n)))
    {
        Some(m) => r.flat |= m,
        None => r.unprovable = Some("a flat input without a location below 64".into()),
    };
    for &var in iface {
        let Some(&(sc, pointee)) = p.vars.get(&var) else {
            continue;
        };
        if sc != SC_INPUT {
            continue;
        }
        if let Some(b) = p.dec(var, DEC_BUILT_IN) {
            if matches!(b, BI_BARY_COORD_KHR | BI_BARY_COORD_NO_PERSP_KHR) {
                r.unprovable = Some(
                    "it reads BaryCoordKHR (vertex order follows the provoking vertex)".into(),
                );
            }
            continue;
        }
        if p.has_dec(var, DEC_PER_VERTEX_KHR) {
            r.unprovable = Some("it reads a PerVertexKHR input".into());
            continue;
        }
        let var_loc = p.dec(var, DEC_LOCATION);
        let var_flat = p.has_dec(var, DEC_FLAT);
        match p.members(pointee) {
            Some(members) => {
                let mut next = var_loc;
                for (i, &mt) in members.iter().enumerate() {
                    let i = i as u32;
                    if p.mdec(pointee, i, DEC_PER_VERTEX_KHR).is_some() {
                        r.unprovable = Some("it reads a PerVertexKHR input".into());
                    }
                    if p.mdec(pointee, i, DEC_BUILT_IN).is_some() {
                        continue;
                    }
                    let loc = p.mdec(pointee, i, DEC_LOCATION).or(next);
                    if var_flat || p.mdec(pointee, i, DEC_FLAT).is_some() {
                        flat_at(&mut r, loc, mt);
                    }
                    next = loc.and_then(|l| p.locations(mt, 0).and_then(|n| l.checked_add(n)));
                }
            }
            None if var_flat => flat_at(&mut r, var_loc, pointee),
            None => {}
        }
    }
    r
}

/// The words of `code_size` bytes of SPIR-V at `code`, copied (the app's buffer may be unaligned).
///
/// # Safety
/// `code` points to `code_size` readable bytes.
pub unsafe fn words(code: *const u32, code_size: usize) -> Result<Vec<u32>, String> {
    if code.is_null() || !code_size.is_multiple_of(4) || code_size / 4 > MAX_WORDS {
        return Err(format!("code size {code_size}"));
    }
    let mut v = vec![0u32; code_size / 4];
    // SAFETY: caller's contract; v holds code_size bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.cast::<u8>(), v.as_mut_ptr().cast::<u8>(), code_size)
    };
    Ok(v)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn fixture(name: &str) -> Vec<u32> {
        let path = format!("{}/tests/data/spirv/{name}.spv", env!("CARGO_MANIFEST_DIR"));
        let b = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn vertex(name: &str) -> VertexOut {
        let m = summarize(&fixture(name)).unwrap();
        match &m.entry(MODEL_VERTEX, b"main").unwrap().info {
            Info::Vertex(v) => v.clone(),
            o => panic!("{o:?}"),
        }
    }

    fn fragment(name: &str) -> FragIn {
        let m = summarize(&fixture(name)).unwrap();
        match &m.entry(MODEL_FRAGMENT, b"main").unwrap().info {
            Info::Fragment(f) => f.clone(),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn flat_outputs_from_uniforms_push_constants_and_instance_inputs_are_per_primitive() {
        let v = vertex("vs_flat_uniform");
        assert_eq!(v.unplaced, None);
        // location 0: smooth, from the per-vertex position input (location 0)
        assert_eq!(
            v.at(0),
            Taint {
                attrs: 1,
                per_vertex: false
            }
        );
        // location 1: flat, uniform + push constant + gl_InstanceIndex
        assert_eq!(v.at(1), Taint::NONE);
        // location 2: flat, from input location 3 (per-instance in the pipeline test)
        assert_eq!(
            v.at(2),
            Taint {
                attrs: 1 << 3,
                per_vertex: false
            }
        );
        assert!(v.at(2).per_primitive(1 << 3));
        assert!(!v.at(2).per_primitive(0));
        assert_eq!(v.builtins, Taint::NONE);
    }

    #[test]
    fn vertex_index_and_branches_on_it_are_per_vertex() {
        let v = vertex("vs_flat_branch");
        assert!(v.at(1).per_vertex, "{v:?}");
        assert!(vertex("vs_vertex_index").at(1).per_vertex);
    }

    #[test]
    fn values_through_functions_and_pointer_parameters_keep_their_sources() {
        // spirv-opt -O (Blender compiles with shaderc's performance level, vk_shader_compiler.cc:210-220)
        // inlines the calls: exact
        let o = vertex("vs_func_opt");
        assert_eq!(o.at(1), Taint::NONE, "{o:?}");
        assert_eq!(
            o.at(2),
            Taint {
                attrs: 1 << 1,
                per_vertex: false
            }
        );
        // unoptimized: the two calls of scale() share its parameter (context-insensitive), so location 1
        // also gets input 1: more than the truth, never less
        let v = vertex("vs_func");
        assert_eq!(
            v.at(1),
            Taint {
                attrs: 1 << 1,
                per_vertex: false
            },
            "{v:?}"
        );
        assert_eq!(
            v.at(2),
            Taint {
                attrs: 1 << 1,
                per_vertex: false
            }
        );
    }

    #[test]
    fn modf_and_frexp_store_through_their_pointer_and_unknown_sets_are_per_vertex() {
        let v = vertex("vs_extinst");
        let from_pos = Taint {
            attrs: 1,
            per_vertex: false,
        };
        assert_eq!(v.at(1), from_pos, "modf's whole part: {v:?}");
        assert_eq!(v.at(2), from_pos, "modf's fraction");
        assert_eq!(v.at(3), from_pos, "frexp's exponent");
        assert!(v.at(4).per_vertex, "an unknown extended set");
    }

    #[test]
    fn a_shader_that_writes_a_buffer_makes_buffer_loads_per_vertex() {
        let v = vertex("vs_ssbo_write");
        assert!(v.at(1).per_vertex);
        assert_eq!(v.at(2), Taint::NONE, "push constants stay per-primitive");
    }

    #[test]
    fn layer_output_from_vertex_index_is_a_per_vertex_builtin() {
        let v = vertex("vs_layer");
        assert!(v.builtins.per_vertex);
        assert_eq!(
            vertex("vs_flat_uniform").builtins,
            Taint::NONE,
            "gl_Position and gl_PointSize are ignored"
        );
    }

    #[test]
    fn block_members_are_tracked_one_by_one() {
        let v = vertex("vs_block");
        assert_eq!(v.unplaced, None);
        assert_eq!(
            v.at(4),
            Taint {
                attrs: 1,
                per_vertex: false
            },
            "{v:?}"
        );
        assert_eq!(v.at(5), Taint::NONE);
    }

    #[test]
    fn fragment_flat_inputs_and_barycentrics() {
        let f = fragment("fs_flat");
        assert_eq!(f.flat, 1 << 1 | 1 << 2);
        assert_eq!(f.unprovable, None);
        assert!(
            fragment("fs_bary")
                .unprovable
                .unwrap()
                .contains("BaryCoordKHR")
        );
        let b = fragment("fs_block");
        assert_eq!(b.flat, 1 << 5, "{b:?}");
    }

    #[test]
    fn broken_modules_have_no_summary() {
        let mut w = fixture("vs_flat_uniform");
        assert!(summarize(&w[..4]).is_err());
        w[0] = 0x1234;
        assert!(summarize(&w).unwrap_err().contains("magic"));
        let mut w = fixture("vs_flat_uniform");
        let n = w.len();
        w[n - 1] = 0x7fff_7fff;
        assert!(summarize(&w).is_err(), "a length past the end");
        let mut w = fixture("vs_flat_uniform");
        w[5] = 1 << 16 | 0x7ff0;
        assert!(summarize(&w).unwrap_err().contains("unknown opcode"));
    }

    #[test]
    fn hash_is_fnv1a() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
