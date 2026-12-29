//! The rest of the SM5 instruction set in the DXBC compute front end:
//! switch, indexable temps, bit fields, f16, sincos/swapc, compare-exchange, append/consume
//! counters and fence-only sync.
//!
//! Each emitted module runs in a small reference interpreter of our IR (one thread at a time,
//! every memory access bounds-checked so a missing D3D bounds check panics). The expected values
//! are the MSL path's: the GPU-verified D3D results of vmmate-dxbc tests/shaders/alu.rs and
//! cs.rs, and Rust transcriptions of the MSL path's formulas (msl/mod.rs) over random and edge
//! inputs. With VMMATE_AIR_LLVM_DIS_NEW set, every module also goes through llvm-dis.

use std::collections::HashMap;
use vmmate_air::air::AirTarget;
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::dxbc::{self, Fallback};
use vmmate_air::ir::{
    BinOp, CastOp, Const, FloatPred, Inst, IntPred, Md, Module, Type, TypeId, Value,
};
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::Options;
use vmmate_dxbc::opcodes::reg;

// ---- shaders ----

fn cs_with(group: u32, body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Compute, 5, 0);
    a.full("dcl_temps", 0, &[], &[], &[4]);
    a.full("dcl_thread_group", 0, &[], &[], &[group, 1, 1]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn sel(i: u32, lane: &str) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], lane)
}

fn imm(v: u32) -> Opnd {
    Opnd::imm1(v)
}

fn dcl_uav_raw(a: &mut Asm, n: u32) {
    a.ins(
        "dcl_unordered_access_view_raw",
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
    );
}

fn dcl_uav_structured(a: &mut Asm, n: u32, stride: u32) {
    a.full(
        "dcl_unordered_access_view_structured",
        0,
        &[],
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
        &[stride],
    );
}

fn dcl_tgsm_raw(a: &mut Asm, n: u32, bytes: u32) {
    a.full(
        "dcl_thread_group_shared_memory_raw",
        0,
        &[],
        &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[n])],
        &[bytes],
    );
}

fn cb_row(i: u32, swz: &str) -> Opnd {
    cb(0, i, swz)
}

/// An alu.rs-style case as a compute shader: A, B, C in cb0[0..3], the body computes r0.xy,
/// which goes to u0[0..2].
fn alu_cs(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    cs_with(1, |a| {
        a.ins(
            "dcl_constant_buffer",
            &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 3], "xyzw")],
        );
        dcl_uav_raw(a, 0);
        a.ins("mov", &[r(0, "xyzw"), Opnd::imm([0; 4])]);
        body(a);
        a.ins("store_raw", &[u(0, "xy"), imm(0), rs(0, "xyxx")]);
    })
}

/// x# register with an immediate row and an optional relative part.
fn xreg(n: u32, row: u32, rel: Option<Opnd>, sel: (u32, u32)) -> Opnd {
    let idx = match rel {
        Some(o) => Idx::Rel(row, o),
        None => Idx::Imm(row),
    };
    Opnd::new(reg::INDEXABLE_TEMP, 4, sel, &[Idx::Imm(n), idx])
}

const XYZW: (u32, u32) = (0, 0xf);
const SWZ_XYZW: (u32, u32) = (1, 0xe4);

// ---- the reference interpreter ----

#[derive(Clone, Copy, Debug, PartialEq)]
struct Ptr {
    mem: usize,
    off: u64,
}

#[derive(Clone, Debug, PartialEq)]
enum V {
    I(u64),
    F(f32),
    H(u16),
    P(Ptr),
    Vec(Vec<V>),
}

impl V {
    fn i(&self) -> u64 {
        match self {
            V::I(v) => *v,
            o => panic!("not an int: {o:?}"),
        }
    }
    fn f(&self) -> f32 {
        match self {
            V::F(v) => *v,
            o => panic!("not a float: {o:?}"),
        }
    }
    fn p(&self) -> Ptr {
        match self {
            V::P(v) => *v,
            o => panic!("not a pointer: {o:?}"),
        }
    }
}

/// f32 to f16 bits, round to nearest even (IEEE, as LLVM's fptrunc and MSL's half(f)).
fn f32_to_f16(f: f32) -> u16 {
    let b = f.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        return sign
            | 0x7c00
            | if man != 0 {
                0x200 | (man >> 13) as u16
            } else {
                0
            };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    let (m, shift) = if e <= 0 {
        if e < -10 {
            return sign;
        }
        (man | 0x80_0000, (14 - e) as u32)
    } else {
        (man, 13)
    };
    let half_bit = 1u32 << (shift - 1);
    let rest = m & ((1 << shift) - 1);
    let mut h = m >> shift;
    if rest > half_bit || (rest == half_bit && h & 1 == 1) {
        h += 1;
    }
    let out = if e <= 0 { h } else { ((e as u32) << 10) + h };
    sign | out as u16
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0f32 } else { 1.0 };
    let exp = (h >> 10) & 0x1f;
    let man = f32::from(h & 0x3ff);
    match exp {
        0 => sign * man * 2f32.powi(-24),
        0x1f if man == 0.0 => sign * f32::INFINITY,
        0x1f => f32::NAN,
        e => sign * (1.0 + man / 1024.0) * 2f32.powi(i32::from(e) - 15),
    }
}

struct Interp<'m> {
    m: &'m Module,
    mems: Vec<Vec<u8>>,
    globals: HashMap<u32, Ptr>,
    /// Every call to a function without a body: (name, argument values).
    trace: Vec<(String, Vec<V>)>,
}

impl<'m> Interp<'m> {
    fn new(m: &'m Module) -> Self {
        Interp {
            m,
            mems: Vec::new(),
            globals: HashMap::new(),
            trace: Vec::new(),
        }
    }

    fn ty(&self, t: TypeId) -> &Type {
        &self.m.types[t.0 as usize]
    }

    fn width(&self, t: TypeId) -> u32 {
        match self.ty(t) {
            Type::Int(w) => *w,
            o => panic!("not an int type: {o:?}"),
        }
    }

    fn size(&self, t: TypeId) -> u64 {
        vmmate_air::air::size_align(self.m, t).unwrap().0
    }

    fn alloc(&mut self, bytes: u64) -> Ptr {
        self.mems.push(vec![0; bytes as usize]);
        Ptr {
            mem: self.mems.len() - 1,
            off: 0,
        }
    }

    fn buffer(&mut self, words: &[u32]) -> Ptr {
        let p = self.alloc(words.len() as u64 * 4);
        for (k, w) in words.iter().enumerate() {
            self.mems[p.mem][k * 4..k * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        p
    }

    fn words(&self, p: Ptr) -> Vec<u32> {
        self.mems[p.mem]
            .chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn bytes(&mut self, p: Ptr, n: u64) -> &mut [u8] {
        let m = &mut self.mems[p.mem];
        let (a, b) = (p.off as usize, (p.off + n) as usize);
        assert!(
            b <= m.len(),
            "access [{a}, {b}) out of a {}-byte memory",
            m.len()
        );
        &mut m[a..b]
    }

    fn load(&mut self, p: Ptr, t: TypeId) -> V {
        match self.ty(t).clone() {
            Type::Int(w) => {
                let n = u64::from(w.div_ceil(8));
                let mut b = [0u8; 8];
                b[..n as usize].copy_from_slice(self.bytes(p, n));
                V::I(u64::from_le_bytes(b))
            }
            Type::Float => {
                let b = self.bytes(p, 4);
                V::F(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            Type::Half => {
                let b = self.bytes(p, 2);
                V::H(u16::from_le_bytes([b[0], b[1]]))
            }
            Type::Vector { len, elem } => {
                let es = self.size(elem);
                V::Vec(
                    (0..u64::from(len))
                        .map(|k| {
                            self.load(
                                Ptr {
                                    mem: p.mem,
                                    off: p.off + k * es,
                                },
                                elem,
                            )
                        })
                        .collect(),
                )
            }
            o => panic!("load of {o:?}"),
        }
    }

    fn store(&mut self, p: Ptr, v: &V, t: TypeId) {
        match (self.ty(t).clone(), v) {
            (Type::Int(w), V::I(x)) => {
                let n = u64::from(w.div_ceil(8));
                let b = x.to_le_bytes();
                self.bytes(p, n).copy_from_slice(&b[..n as usize]);
            }
            (Type::Float, V::F(x)) => self.bytes(p, 4).copy_from_slice(&x.to_le_bytes()),
            (Type::Half, V::H(x)) => self.bytes(p, 2).copy_from_slice(&x.to_le_bytes()),
            (o, v) => panic!("store of {v:?} as {o:?}"),
        }
    }

    fn konst(&mut self, c: u32) -> V {
        match self.m.consts[c as usize].clone() {
            Const::Int { bits, .. } => V::I(bits),
            Const::Float { ty, bits } => match self.ty(ty) {
                Type::Half => V::H(bits as u16),
                _ => V::F(f32::from_bits(bits as u32)),
            },
            Const::Null(t) | Const::Undef(t) | Const::Poison(t) => self.zero(t),
            Const::Aggregate { elems, .. } => {
                V::Vec(elems.iter().map(|e| self.konst(e.0)).collect())
            }
        }
    }

    fn zero(&self, t: TypeId) -> V {
        match self.ty(t) {
            Type::Int(_) => V::I(0),
            Type::Float => V::F(0.0),
            Type::Half => V::H(0),
            Type::Vector { len, elem } => V::Vec(vec![self.zero(*elem); *len as usize]),
            Type::Array { len, elem } => V::Vec(vec![self.zero(*elem); *len as usize]),
            o => panic!("zero of {o:?}"),
        }
    }

    fn global(&mut self, g: u32) -> Ptr {
        if let Some(p) = self.globals.get(&g) {
            return *p;
        }
        let gl = self.m.globals[g as usize].clone();
        let p = self.alloc(self.size(gl.ty));
        if let Some(init) = gl.init
            && let (Type::Array { elem, .. }, V::Vec(rows)) =
                (self.ty(gl.ty).clone(), self.konst(init.0))
        {
            let es = self.size(elem);
            for (k, row) in rows.iter().enumerate() {
                if let (Type::Vector { elem: e, .. }, V::Vec(lanes)) = (self.ty(elem).clone(), row)
                {
                    for (j, l) in lanes.iter().enumerate() {
                        let at = Ptr {
                            mem: p.mem,
                            off: k as u64 * es + j as u64 * 4,
                        };
                        self.store(at, l, e);
                    }
                }
            }
        }
        self.globals.insert(g, p);
        p
    }

    /// Run the module's kernel once with these argument values.
    fn run(&mut self, args: &[V]) {
        let m = self.m;
        let f = m
            .functions
            .iter()
            .find(|f| f.body.is_some())
            .expect("a kernel");
        let body = f.body.as_ref().unwrap();
        let mut vals: Vec<Option<V>> = vec![None; body.insts.len()];
        let mut prev = usize::MAX;
        let mut blk = 0usize;
        let mut steps = 0u32;
        'blocks: loop {
            let insts = &body.blocks[blk].insts;
            let mut phis = Vec::new();
            for &id in insts {
                if let Inst::Phi { incoming } = &body.insts[id.0 as usize].inst {
                    let (v, _) = incoming
                        .iter()
                        .find(|(_, b)| b.0 as usize == prev)
                        .unwrap_or_else(|| panic!("phi without an edge from block {prev}"));
                    phis.push((id, self.val(&vals, args, *v)));
                }
            }
            for (id, v) in phis {
                vals[id.0 as usize] = Some(v);
            }
            for &id in insts {
                steps += 1;
                assert!(steps < 2_000_000, "too many steps");
                let d = &body.insts[id.0 as usize];
                let ev = |s: &mut Self, v: Value| s.val(&vals, args, v);
                let out = match &d.inst {
                    Inst::Phi { .. } => continue,
                    Inst::Bin { op, lhs, rhs, .. } => {
                        let (a, b) = (ev(self, *lhs), ev(self, *rhs));
                        self.bin(*op, a, b, d.ty)
                    }
                    Inst::FNeg { val, .. } => V::F(-ev(self, *val).f()),
                    Inst::Cast { op, val, to } => {
                        let v = ev(self, *val);
                        let vt = self.value_ty(body, *val);
                        self.cast(*op, v, vt, *to)
                    }
                    Inst::ICmp { pred, lhs, rhs } => {
                        let w = self.width(self.value_ty(body, *lhs));
                        let (a, b) = (ev(self, *lhs).i(), ev(self, *rhs).i());
                        let s = |x: u64| ((x << (64 - w)) as i64) >> (64 - w);
                        V::I(u64::from(match pred {
                            IntPred::Eq => a == b,
                            IntPred::Ne => a != b,
                            IntPred::Ugt => a > b,
                            IntPred::Uge => a >= b,
                            IntPred::Ult => a < b,
                            IntPred::Ule => a <= b,
                            IntPred::Sgt => s(a) > s(b),
                            IntPred::Sge => s(a) >= s(b),
                            IntPred::Slt => s(a) < s(b),
                            IntPred::Sle => s(a) <= s(b),
                        }))
                    }
                    Inst::FCmp { pred, lhs, rhs, .. } => {
                        let (a, b) = (ev(self, *lhs).f(), ev(self, *rhs).f());
                        let uno = a.is_nan() || b.is_nan();
                        V::I(u64::from(match pred {
                            FloatPred::Oeq => !uno && a == b,
                            FloatPred::One => !uno && a != b,
                            FloatPred::Olt => !uno && a < b,
                            FloatPred::Ole => !uno && a <= b,
                            FloatPred::Ogt => !uno && a > b,
                            FloatPred::Oge => !uno && a >= b,
                            FloatPred::Une => uno || a != b,
                            FloatPred::Ueq => uno || a == b,
                            o => panic!("fcmp {o:?}"),
                        }))
                    }
                    Inst::Select { cond, t, f } => {
                        if ev(self, *cond).i() != 0 {
                            ev(self, *t)
                        } else {
                            ev(self, *f)
                        }
                    }
                    Inst::Alloca { ty, .. } => {
                        let n = self.size(*ty);
                        let p = self.alloc(n);
                        self.mems[p.mem].fill(0xde);
                        V::P(p)
                    }
                    Inst::Load { ptr, .. } => {
                        let p = ev(self, *ptr).p();
                        self.load(p, d.ty)
                    }
                    Inst::Store { val, ptr, .. } => {
                        let (v, p) = (ev(self, *val), ev(self, *ptr).p());
                        let t = self.value_ty(body, *val);
                        self.store(p, &v, t);
                        continue;
                    }
                    Inst::Gep {
                        source,
                        base,
                        indices,
                        ..
                    } => {
                        let mut p = ev(self, *base).p();
                        let mut cur = *source;
                        for (k, ix) in indices.iter().enumerate() {
                            let i = ev(self, *ix).i() as i64;
                            if k > 0 {
                                cur = match self.ty(cur) {
                                    Type::Array { elem, .. } | Type::Vector { elem, .. } => *elem,
                                    o => panic!("gep into {o:?}"),
                                };
                            }
                            p.off = (p.off as i64 + i * self.size(cur) as i64) as u64;
                        }
                        V::P(p)
                    }
                    Inst::Call {
                        callee, args: a, ..
                    } => {
                        let a: Vec<V> = a.iter().map(|v| ev(self, *v)).collect();
                        let name = self.m.functions[callee.0 as usize].name.clone();
                        match self.intrinsic(&name, &a) {
                            Some(v) => v,
                            None => continue,
                        }
                    }
                    Inst::ExtractElement { vec, idx } => {
                        let (v, i) = (ev(self, *vec), ev(self, *idx).i());
                        match v {
                            V::Vec(l) => l[i as usize].clone(),
                            o => panic!("extractelement of {o:?}"),
                        }
                    }
                    Inst::InsertElement { vec, val, idx } => {
                        let (v, x, i) = (ev(self, *vec), ev(self, *val), ev(self, *idx).i());
                        match v {
                            V::Vec(mut l) => {
                                l[i as usize] = x;
                                V::Vec(l)
                            }
                            o => panic!("insertelement into {o:?}"),
                        }
                    }
                    Inst::Br(b) => {
                        prev = blk;
                        blk = b.0 as usize;
                        continue 'blocks;
                    }
                    Inst::CondBr { cond, t, f } => {
                        prev = blk;
                        blk = if ev(self, *cond).i() != 0 { t.0 } else { f.0 } as usize;
                        continue 'blocks;
                    }
                    Inst::Switch {
                        cond,
                        default,
                        cases,
                    } => {
                        let c = ev(self, *cond).i();
                        prev = blk;
                        blk = default.0 as usize;
                        for (k, b) in cases {
                            if self.konst(k.0).i() == c {
                                blk = b.0 as usize;
                            }
                        }
                        continue 'blocks;
                    }
                    Inst::Ret(_) => return,
                    Inst::Unreachable => panic!("reached unreachable"),
                    o => panic!("instruction {o:?}"),
                };
                vals[id.0 as usize] = Some(out);
            }
            panic!("block {blk} has no terminator");
        }
    }

    fn value_ty(&self, body: &vmmate_air::ir::Body, v: Value) -> TypeId {
        match v {
            Value::Inst(i) => body.insts[i.0 as usize].ty,
            Value::Const(c) => self.m.consts[c.0 as usize].ty(),
            Value::Arg(n) => {
                let f = self.m.functions.iter().find(|f| f.body.is_some()).unwrap();
                match self.ty(f.ty) {
                    Type::Function { params, .. } => params[n as usize],
                    _ => unreachable!(),
                }
            }
            Value::Global(g) => {
                let gl = &self.m.globals[g.0 as usize];
                self.m
                    .types
                    .iter()
                    .position(|t| {
                        *t == Type::Ptr {
                            pointee: gl.ty,
                            addrspace: gl.addrspace,
                        }
                    })
                    .map(|p| TypeId(p as u32))
                    .unwrap()
            }
            Value::Func(_) => panic!("function value"),
        }
    }

    fn val(&mut self, vals: &[Option<V>], args: &[V], v: Value) -> V {
        match v {
            Value::Const(c) => self.konst(c.0),
            Value::Arg(n) => args[n as usize].clone(),
            Value::Inst(i) => vals[i.0 as usize]
                .clone()
                .unwrap_or_else(|| panic!("%{} used before it is defined", i.0)),
            Value::Global(g) => V::P(self.global(g.0)),
            Value::Func(_) => panic!("function value"),
        }
    }

    fn bin(&self, op: BinOp, a: V, b: V, t: TypeId) -> V {
        if let (V::F(x), V::F(y)) = (&a, &b) {
            return V::F(match op {
                BinOp::FAdd => x + y,
                BinOp::FSub => x - y,
                BinOp::FMul => x * y,
                BinOp::FDiv => x / y,
                o => panic!("float {o:?}"),
            });
        }
        let w = self.width(t);
        let mask = if w == 64 { u64::MAX } else { (1 << w) - 1 };
        let (x, y) = (a.i(), b.i());
        let s = |v: u64| ((v << (64 - w)) as i64) >> (64 - w);
        let r = match op {
            BinOp::Add => x.wrapping_add(y),
            BinOp::Sub => x.wrapping_sub(y),
            BinOp::Mul => x.wrapping_mul(y),
            BinOp::UDiv => x / y,
            BinOp::URem => x % y,
            BinOp::SDiv => (s(x) / s(y)) as u64,
            BinOp::SRem => (s(x) % s(y)) as u64,
            BinOp::And => x & y,
            BinOp::Or => x | y,
            BinOp::Xor => x ^ y,
            BinOp::Shl | BinOp::LShr | BinOp::AShr => {
                assert!(y < u64::from(w), "shift by {y} of an i{w} is poison");
                match op {
                    BinOp::Shl => x << y,
                    BinOp::LShr => x >> y,
                    _ => (s(x) >> y) as u64,
                }
            }
            o => panic!("int {o:?}"),
        };
        V::I(r & mask)
    }

    fn cast(&self, op: CastOp, v: V, from: TypeId, to: TypeId) -> V {
        match op {
            CastOp::Trunc => {
                let w = self.width(to);
                V::I(v.i() & ((1u64 << w) - 1))
            }
            CastOp::ZExt => V::I(v.i()),
            CastOp::SExt => {
                let (wf, wt) = (self.width(from), self.width(to));
                let s = ((v.i() << (64 - wf)) as i64) >> (64 - wf);
                V::I(s as u64 & if wt == 64 { u64::MAX } else { (1 << wt) - 1 })
            }
            CastOp::FpTrunc => V::H(f32_to_f16(v.f())),
            CastOp::FpExt => match v {
                V::H(h) => V::F(f16_to_f32(h)),
                o => panic!("fpext of {o:?}"),
            },
            CastOp::BitCast => match (v, self.ty(to)) {
                (V::I(b), Type::Float) => V::F(f32::from_bits(b as u32)),
                (V::I(b), Type::Half) => V::H(b as u16),
                (V::F(f), Type::Int(32)) => V::I(u64::from(f.to_bits())),
                (V::H(h), Type::Int(16)) => V::I(u64::from(h)),
                (V::P(p), Type::Ptr { .. }) => V::P(p),
                (o, t) => panic!("bitcast of {o:?} to {t:?}"),
            },
            o => panic!("cast {o:?}"),
        }
    }

    fn intrinsic(&mut self, name: &str, a: &[V]) -> Option<V> {
        self.trace.push((name.to_string(), a.to_vec()));
        let u = |k: usize| a[k].i() as u32;
        let f = |k: usize| a[k].f();
        let fv = |x: f32| Some(V::F(x));
        let iv = |x: u32| Some(V::I(u64::from(x)));
        if let Some(rest) = name.strip_prefix("air.atomic.") {
            if rest == "fence" {
                return None;
            }
            let (_, op) = rest.split_once('.').unwrap();
            let p = a[0].p();
            let i32t = self
                .m
                .types
                .iter()
                .position(|t| *t == Type::Int(32))
                .unwrap();
            let t = TypeId(i32t as u32);
            let old = self.load(p, t).i() as u32;
            if op == "cmpxchg.weak.i32" {
                let e = a[1].p();
                let want = self.load(e, t).i() as u32;
                if old == want {
                    self.store(p, &a[2], t);
                } else {
                    self.store(e, &V::I(u64::from(old)), t);
                }
                return iv(old);
            }
            let v = u(1);
            let new = match op {
                "add.u.i32" => old.wrapping_add(v),
                "sub.u.i32" => old.wrapping_sub(v),
                "and.u.i32" => old & v,
                "or.u.i32" => old | v,
                "xor.u.i32" => old ^ v,
                "max.u.i32" => old.max(v),
                "min.u.i32" => old.min(v),
                "max.s.i32" => (old as i32).max(v as i32) as u32,
                "min.s.i32" => (old as i32).min(v as i32) as u32,
                "xchg.i32" => v,
                o => panic!("atomic {o}"),
            };
            self.store(p, &V::I(u64::from(new)), t);
            return iv(old);
        }
        match name {
            "air.wg.barrier" => None,
            "llvm.memset.p0i8.i64" => {
                let (p, n) = (a[0].p(), a[2].i());
                let byte = a[1].i() as u8;
                self.bytes(p, n).fill(byte);
                None
            }
            "air.fast_fabs.f32" => fv(f(0).abs()),
            "air.fast_fmin.f32" => fv(f(0).min(f(1))),
            "air.fast_fmax.f32" => fv(f(0).max(f(1))),
            "air.fast_sqrt.f32" => fv(f(0).sqrt()),
            "air.fma.f32" => fv(f(0).mul_add(f(1), f(2))),
            "air.dot.v2f32" | "air.dot.v3f32" | "air.dot.v4f32" => match (&a[0], &a[1]) {
                (V::Vec(x), V::Vec(y)) => fv(x.iter().zip(y).map(|(p, q)| p.f() * q.f()).sum()),
                o => panic!("dot of {o:?}"),
            },
            "air.fast_rsqrt.f32" => fv(1.0 / f(0).sqrt()),
            "air.fast_exp2.f32" => fv(f(0).exp2()),
            "air.fast_log2.f32" => fv(f(0).log2()),
            "air.fast_fract.f32" => fv(f(0) - f(0).floor()),
            "air.fast_rint.f32" => fv(f(0).round_ties_even()),
            "air.fast_floor.f32" => fv(f(0).floor()),
            "air.fast_ceil.f32" => fv(f(0).ceil()),
            "air.fast_trunc.f32" => fv(f(0).trunc()),
            "air.fast_saturate.f32" => fv(if f(0).is_nan() {
                0.0
            } else {
                f(0).clamp(0.0, 1.0)
            }),
            "air.fast_sin.f32" => fv(f(0).sin()),
            "air.fast_cos.f32" => fv(f(0).cos()),
            "air.convert.s.i32.f.f32" => iv(f(0) as i32 as u32),
            "air.convert.u.i32.f.f32" => iv(f(0) as u32),
            "air.convert.f.f32.s.i32" => fv(u(0) as i32 as f32),
            "air.convert.f.f32.u.i32" => fv(u(0) as f32),
            "air.popcount.i32" => iv(u(0).count_ones()),
            "air.reverse_bits.i32" => iv(u(0).reverse_bits()),
            "air.clz.i32" => iv(u(0).leading_zeros()),
            "air.ctz.i32" => iv(u(0).trailing_zeros()),
            o => panic!("intrinsic {o}"),
        }
    }
}

/// Kernel parameter k -> [[buffer(n)]] location, from the air.buffer argument metadata.
fn buffer_locations(m: &Module) -> HashMap<u32, u32> {
    let s = |id: Option<vmmate_air::ir::MdId>| -> Option<&Md> { id.map(|i| &m.md[i.0 as usize]) };
    let int = |md: Option<&Md>| match md {
        Some(Md::Value(Value::Const(c))) => match &m.consts[c.0 as usize] {
            Const::Int { bits, .. } => Some(*bits as u32),
            _ => None,
        },
        _ => None,
    };
    let mut out = HashMap::new();
    for md in &m.md {
        let Md::Node { ops, .. } = md else { continue };
        if ops.len() < 4 {
            continue;
        }
        let is =
            |k: usize, want: &str| matches!(s(ops[k]), Some(Md::String(b)) if b == want.as_bytes());
        if is(1, "air.buffer")
            && is(2, "air.location_index")
            && let (Some(k), Some(loc)) = (int(s(ops[0])), int(s(ops[3])))
        {
            out.insert(k, loc);
        }
    }
    out
}

/// What a dispatch binds: buffers by [[buffer(n)]] slot (as u32 words).
struct Dispatch {
    threads: u32,
    group: u32,
    buffers: HashMap<u32, Vec<u32>>,
}

/// Run every thread of a dispatch one after another; returns the buffers after the run and the
/// trace of intrinsic calls of the last thread.
/// Intrinsic calls: (name, argument values).
type Trace = Vec<(String, Vec<V>)>;

fn dispatch(m: &Module, d: Dispatch) -> (HashMap<u32, Vec<u32>>, Trace) {
    let mut it = Interp::new(m);
    let locs = buffer_locations(m);
    let f = m.functions.iter().find(|f| f.body.is_some()).unwrap();
    let Type::Function { params, .. } = &m.types[f.ty.0 as usize] else {
        unreachable!()
    };
    let mut bound = HashMap::new();
    for (&slot, words) in &d.buffers {
        bound.insert(slot, it.buffer(words));
    }
    let mut trace = Vec::new();
    for t in 0..d.threads {
        it.trace.clear();
        let (lid, gid) = (t % d.group, t / d.group);
        let mut builtin = 0;
        let mut tg = HashMap::new();
        let args: Vec<V> = params
            .iter()
            .enumerate()
            .map(|(k, &pt)| match &m.types[pt.0 as usize] {
                Type::Ptr { .. } => {
                    let slot = locs[&(k as u32)];
                    let b = bound.get(&slot).copied();
                    V::P(b.unwrap_or_else(|| *tg.entry(slot).or_insert_with(|| it.alloc(0))))
                }
                ty => {
                    builtin += 1;
                    let v3 = |a: u32| V::Vec(vec![V::I(u64::from(a)), V::I(0), V::I(0)]);
                    match (builtin, ty) {
                        (1, Type::Vector { .. }) => v3(t),
                        (2, Type::Vector { .. }) => v3(gid),
                        (3, Type::Vector { .. }) => v3(lid),
                        (4, _) => V::I(u64::from(lid)),
                        o => panic!("builtin {o:?}"),
                    }
                }
            })
            .collect();
        it.run(&args);
        trace = std::mem::take(&mut it.trace);
    }
    let out = bound.iter().map(|(&s, &p)| (s, it.words(p))).collect();
    (out, trace)
}

fn module(bytes: &[u8], opts: Options) -> Module {
    let (m, _) =
        dxbc::air_module(bytes, opts, &AirTarget::default()).unwrap_or_else(|e| panic!("{e:?}"));
    llvm_dis(&m);
    m
}

/// With VMMATE_AIR_ISA_DUMP set to a directory, each module is also written there as a
/// metallib (for Apple's metal-opt lint and AIR-CHECK).
fn dump(m: &Module) {
    let Some(dir) = std::env::var_os("VMMATE_AIR_ISA_DUMP") else {
        return;
    };
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let k = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lib =
        vmmate_air::air::metallib(&[m], &AirTarget::default(), &BitcodeOptions::default()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let name = format!("isa-{}-{k}.metallib", std::process::id());
    std::fs::write(std::path::Path::new(&dir).join(name), lib).unwrap();
}

fn llvm_dis(m: &Module) {
    dump(m);
    let Some(tool) = std::env::var_os("VMMATE_AIR_LLVM_DIS_NEW") else {
        return;
    };
    let bc = bitcode::write(
        m,
        &BitcodeOptions {
            darwin_wrapper: false,
            ..Default::default()
        },
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("air-isa-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let f = dir.join(format!(
        "m{}.bc",
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&f, bc).unwrap();
    let out = std::process::Command::new(&tool)
        .arg(&f)
        .arg("-o")
        .arg("/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "llvm-dis: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_file(&f);
}

/// Run an alu_cs shader with cb0 = abc; returns r0.xy.
fn run_alu(m: &Module, abc: [[u32; 4]; 3]) -> [u32; 2] {
    let cbuf: Vec<u32> = abc.iter().flatten().copied().collect();
    let (out, _) = dispatch(
        m,
        Dispatch {
            threads: 1,
            group: 1,
            buffers: HashMap::from([(16, cbuf), (0, vec![0; 2]), (30, vec![8])]),
        },
    );
    [out[&0][0], out[&0][1]]
}

// ---- the alu.rs cases (GPU-verified D3D results of the MSL path) ----

const F: fn(f32) -> u32 = f32::to_bits;
const Z: [u32; 4] = [0; 4];
const M: u32 = u32::MAX;

fn unary(op: &'static str) -> Vec<u8> {
    alu_cs(|a| {
        a.ins(op, &[r(0, "xy"), cb_row(0, "xyxx")]);
    })
}

fn switch_shader() -> Vec<u8> {
    alu_cs(|p| {
        let sel = Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x");
        p.ins("switch", &[sel])
            .ins("case", &[imm(1)])
            .ins("mov", &[r(0, "x"), imm(10)])
            .ins("break", &[])
            .ins("case", &[imm(2)])
            .ins("case", &[imm(3)])
            .ins("mov", &[r(0, "x"), imm(20)])
            .ins("break", &[])
            .ins("default", &[])
            .ins("mov", &[r(0, "x"), imm(99)])
            .ins("break", &[])
            .ins("endswitch", &[]);
    })
}

#[test]
fn alu_reference_cases_match_the_msl_path() {
    let ubfe = || {
        alu_cs(|p| {
            p.ins(
                "ubfe",
                &[
                    r(0, "xy"),
                    cb_row(1, "xyxx"),
                    cb_row(2, "xyxx"),
                    cb_row(0, "xyxx"),
                ],
            );
        })
    };
    let ibfe = || {
        alu_cs(|p| {
            p.ins(
                "ibfe",
                &[
                    r(0, "xy"),
                    cb_row(1, "xyxx"),
                    cb_row(2, "xyxx"),
                    cb_row(0, "xyxx"),
                ],
            );
        })
    };
    let bfi = alu_cs(|p| {
        p.ins(
            "bfi",
            &[
                r(0, "xy"),
                cb_row(0, "xyxx"),
                cb_row(1, "xyxx"),
                cb_row(2, "xyxx"),
                Opnd::imm([M; 4]),
            ],
        );
    });
    let swapc = alu_cs(|p| {
        p.ins("mov", &[r(1, "xyzw"), cb_row(0, "xyzw")])
            .ins("mov", &[r(2, "xyzw"), cb_row(1, "xyzw")])
            .ins(
                "swapc",
                &[
                    r(1, "xy"),
                    r(2, "xy"),
                    cb_row(2, "xyxx"),
                    rs(1, "xyxx"),
                    rs(2, "xyxx"),
                ],
            )
            .ins("mov", &[r(0, "x"), rs(1, "x")])
            .ins("mov", &[r(0, "y"), rs(2, "y")]);
    });
    type Case = (&'static str, Vec<u8>, [[u32; 4]; 3], [u32; 2]);
    let cases: Vec<Case> = vec![
        (
            "countbits",
            unary("countbits"),
            [[0xf0f0_0001, 0, 0, 0], Z, Z],
            [9, 0],
        ),
        (
            "firstbit_hi",
            unary("firstbit_hi"),
            [[0x0001_0000, 0, 0, 0], Z, Z],
            [15, M],
        ),
        (
            "firstbit_lo",
            unary("firstbit_lo"),
            [[0x0001_0000, 0, 0, 0], Z, Z],
            [16, M],
        ),
        (
            "firstbit_shi neg/pos",
            unary("firstbit_shi"),
            [[0xffff_0000, 5, 0, 0], Z, Z],
            [16, 29],
        ),
        (
            "firstbit_shi -1/0",
            unary("firstbit_shi"),
            [[M, 0, 0, 0], Z, Z],
            [M, M],
        ),
        (
            "ubfe field / wide",
            ubfe(),
            [
                [0x1234_5678, 0x1234_5678, 0, 0],
                [8, 20, 0, 0],
                [4, 20, 0, 0],
            ],
            [0x67, 0x123],
        ),
        (
            "ubfe width 0 / width 32",
            ubfe(),
            [
                [0x1234_5678, 0x1234_5678, 0, 0],
                [0, 32, 0, 0],
                [4, 4, 0, 0],
            ],
            [0, 0],
        ),
        (
            "ibfe sign extends",
            ibfe(),
            [
                [0x1234_5f78, 0x8000_0000, 0, 0],
                [8, 20, 0, 0],
                [4, 20, 0, 0],
            ],
            [0xffff_fff7, 0xffff_f800],
        ),
        (
            "bfi",
            bfi,
            [[8, 0, 0, 0], [4, 4, 0, 0], [0xab, 0xab, 0, 0]],
            [0xffff_fabf, M],
        ),
        (
            "bfrev",
            unary("bfrev"),
            [[1, 0x8000_0000, 0, 0], Z, Z],
            [0x8000_0000, 1],
        ),
        (
            "f32tof16",
            unary("f32tof16"),
            [[F(1.0), F(-2.5), 0, 0], Z, Z],
            [0x3c00, 0xc100],
        ),
        (
            "f16tof32",
            unary("f16tof32"),
            [[0x3c00, 0xffff_c100, 0, 0], Z, Z],
            [F(1.0), F(-2.5)],
        ),
        (
            "swapc with aliased destinations",
            swapc,
            [[1, 2, 0, 0], [3, 4, 0, 0], [M, 0, 0, 0]],
            [3, 4],
        ),
        (
            "switch case 1",
            switch_shader(),
            [[1, 0, 0, 0], Z, Z],
            [10, 0],
        ),
        (
            "switch empty case falls through",
            switch_shader(),
            [[2, 0, 0, 0], Z, Z],
            [20, 0],
        ),
        (
            "switch case 3",
            switch_shader(),
            [[3, 0, 0, 0], Z, Z],
            [20, 0],
        ),
        (
            "switch default",
            switch_shader(),
            [[7, 0, 0, 0], Z, Z],
            [99, 0],
        ),
    ];
    for (name, bytes, abc, want) in cases {
        let m = module(&bytes, Options::default());
        assert_eq!(run_alu(&m, abc), want, "{name}");
    }
}

// ---- the MSL path's formulas on random and edge inputs ----

/// The MSL path's ubfe / ibfe (msl/mod.rs), per component.
fn msl_bfe(signed: bool, w: u32, o: u32, x: u32) -> u32 {
    let (w, o) = (w & 31, o & 31);
    if w == 0 {
        return 0;
    }
    let l = 32u32.wrapping_sub(w).wrapping_sub(o) & 31;
    let r = 32u32.wrapping_sub(w) & 31;
    if w + o < 32 {
        if signed {
            (((x << l) as i32) >> r) as u32
        } else {
            (x << l) >> r
        }
    } else if signed {
        ((x as i32) >> o) as u32
    } else {
        x >> o
    }
}

fn msl_bfi(w: u32, o: u32, ins: u32, base: u32) -> u32 {
    let o = o & 31;
    let m = ((1u32 << (w & 31)).wrapping_sub(1)) << o;
    ((ins << o) & m) | (base & !m)
}

fn msl_firstbit(op: &str, a: u32) -> u32 {
    match op {
        "firstbit_hi" if a != 0 => a.leading_zeros(),
        "firstbit_lo" if a != 0 => a.trailing_zeros(),
        "firstbit_shi" if a != 0 && a != M => {
            let s = a as i32;
            ((s ^ (s >> 31)) as u32).leading_zeros()
        }
        _ => M,
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
}

fn inputs(n: usize) -> Vec<[u32; 4]> {
    let edge = [
        0,
        1,
        2,
        15,
        16,
        31,
        32,
        33,
        63,
        0x7fff_ffff,
        0x8000_0000,
        M - 1,
        M,
    ];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::new();
    for &a in &edge {
        for &b in &edge {
            out.push([a, b, rng.next(), rng.next()]);
            out.push([rng.next(), a, b, rng.next()]);
        }
    }
    while out.len() < n {
        let small = |r: &mut Rng| r.next() % 40;
        out.push([small(&mut rng), small(&mut rng), rng.next(), rng.next()]);
        out.push([rng.next(), rng.next(), rng.next(), rng.next()]);
    }
    out
}

#[test]
fn bit_ops_follow_the_msl_formulas() {
    let quad = |op: &'static str, n: usize| {
        alu_cs(move |p| {
            let srcs: Vec<Opnd> = (0..n)
                .map(|k| Opnd::src(reg::CONSTANT_BUFFER, &[0, 0], ["x", "y", "z", "w"][k]))
                .collect();
            let mut ops = vec![r(0, "x")];
            ops.extend(srcs);
            p.ins(op, &ops);
        })
    };
    type Model = Box<dyn Fn([u32; 4]) -> u32>;
    let mods: Vec<(&str, Module, Model)> = vec![
        (
            "ubfe",
            module(&quad("ubfe", 3), Options::default()),
            Box::new(|v| msl_bfe(false, v[0], v[1], v[2])),
        ),
        (
            "ibfe",
            module(&quad("ibfe", 3), Options::default()),
            Box::new(|v| msl_bfe(true, v[0], v[1], v[2])),
        ),
        (
            "bfi",
            module(&quad("bfi", 4), Options::default()),
            Box::new(|v| msl_bfi(v[0], v[1], v[2], v[3])),
        ),
        (
            "firstbit_hi",
            module(&quad("firstbit_hi", 1), Options::default()),
            Box::new(|v| msl_firstbit("firstbit_hi", v[0])),
        ),
        (
            "firstbit_lo",
            module(&quad("firstbit_lo", 1), Options::default()),
            Box::new(|v| msl_firstbit("firstbit_lo", v[0])),
        ),
        (
            "firstbit_shi",
            module(&quad("firstbit_shi", 1), Options::default()),
            Box::new(|v| msl_firstbit("firstbit_shi", v[0])),
        ),
        (
            "countbits",
            module(&quad("countbits", 1), Options::default()),
            Box::new(|v| v[0].count_ones()),
        ),
        (
            "bfrev",
            module(&quad("bfrev", 1), Options::default()),
            Box::new(|v| v[0].reverse_bits()),
        ),
    ];
    for v in inputs(600) {
        for (name, m, want) in &mods {
            let got = run_alu(m, [v, Z, Z])[0];
            assert_eq!(got, want(v), "{name} {v:x?}");
        }
    }
}

#[test]
fn f16_conversions_round_to_nearest_even() {
    let to16 = module(&unary("f32tof16"), Options::default());
    let to32 = module(&unary("f16tof32"), Options::default());
    let tiny = 2f32.powi(-24);
    for (f, h) in [
        (1.0f32, 0x3c00u32),
        (-2.5, 0xc100),
        (65504.0, 0x7bff),
        (65520.0, 0x7c00),
        (f32::INFINITY, 0x7c00),
        (-0.0, 0x8000),
        (tiny, 0x0001),
        (tiny * 0.5, 0x0000),
        (tiny * 1.5, 0x0002),
        (1.0 + 2f32.powi(-11), 0x3c00),
        (1.0 + 3.0 * 2f32.powi(-11), 0x3c02),
    ] {
        assert_eq!(
            run_alu(&to16, [[F(f), 0, 0, 0], Z, Z])[0],
            h,
            "f32tof16({f:e})"
        );
    }
    for (h, f) in [
        (0x3c00u32, 1.0f32),
        (0xdead_3c00, 1.0),
        (0x7c00, f32::INFINITY),
        (0x0001, tiny),
        (0x8000, -0.0),
        (0x7bff, 65504.0),
    ] {
        assert_eq!(
            run_alu(&to32, [[h, 0, 0, 0], Z, Z])[0],
            F(f),
            "f16tof32({h:#x})"
        );
    }
}

#[test]
fn sincos_writes_both_results_and_skips_null() {
    let both = alu_cs(|p| {
        p.ins("sincos", &[r(0, "x"), r(0, "y"), cb_row(0, "xxxx")]);
    });
    let cos_only = alu_cs(|p| {
        p.ins(
            "sincos",
            &[Opnd::bare(reg::NULL, &[]), r(0, "y"), cb_row(0, "xxxx")],
        );
    });
    let sat = alu_cs(|p| {
        p.insc("sincos", 4, &[r(0, "x"), r(0, "y"), cb_row(0, "xxxx")]);
    });
    for a in [0.0f32, 0.5, -1.25, 3.0] {
        let v = run_alu(&module(&both, Options::default()), [[F(a), 0, 0, 0], Z, Z]);
        assert_eq!(v, [F(a.sin()), F(a.cos())], "sincos({a})");
        let v = run_alu(
            &module(&cos_only, Options::default()),
            [[F(a), 0, 0, 0], Z, Z],
        );
        assert_eq!(v, [0, F(a.cos())], "cos only ({a})");
        let v = run_alu(&module(&sat, Options::default()), [[F(a), 0, 0, 0], Z, Z]);
        assert_eq!(
            v,
            [F(a.sin().clamp(0.0, 1.0)), F(a.cos().clamp(0.0, 1.0))],
            "sincos_sat({a})"
        );
    }
}

// ---- switch ----

/// r0.x counts iterations of a loop over i in 0..r1.x, whose switch (on i - 2) adds per case:
/// case -1: 100; case 0 and 1 (shared body): 10 then break; case 3: continue (skips the +1);
/// default: 1000, falling through into case 5: 7 (a non-empty fall-through); every path but
/// continue then adds 1.
fn switch_in_loop() -> Vec<u8> {
    alu_cs(|p| {
        p.ins("mov", &[r(1, "x"), cb_row(0, "xxxx")])
            .ins("mov", &[r(2, "x"), imm(0)])
            .ins("loop", &[])
            .ins("uge", &[r(3, "x"), x(2), x(1)])
            .insc("breakc", 0x80, &[x(3)])
            .ins("iadd", &[r(3, "x"), x(2), imm((-2i32) as u32)])
            .ins("iadd", &[r(2, "x"), x(2), imm(1)])
            .ins("switch", &[x(3)])
            .ins("case", &[imm((-1i32) as u32)])
            .ins("iadd", &[r(0, "x"), x(0), imm(100)])
            .ins("break", &[])
            .ins("case", &[imm(0)])
            .ins("case", &[imm(1)])
            .ins("iadd", &[r(0, "x"), x(0), imm(10)])
            .ins("break", &[])
            .ins("default", &[])
            .ins("iadd", &[r(0, "x"), x(0), imm(1000)])
            .ins("case", &[imm(5)])
            .ins("iadd", &[r(0, "x"), x(0), imm(7)])
            .ins("break", &[])
            .ins("case", &[imm(3)])
            .ins("continue", &[])
            .ins("endswitch", &[])
            .ins("iadd", &[r(0, "x"), x(0), imm(1)])
            .ins("endloop", &[])
            .ins("mov", &[r(0, "y"), x(2)]);
    })
}

fn switch_model(n: u32) -> [u32; 2] {
    let mut acc = 0u32;
    for i in 0..n {
        match i as i32 - 2 {
            -1 => acc += 100,
            0 | 1 => acc += 10,
            3 => continue,
            5 => acc += 7,
            _ => acc += 1007,
        }
        acc += 1;
    }
    [acc, n]
}

#[test]
fn switch_in_a_loop_breaks_the_switch_and_continues_the_loop() {
    let m = module(&switch_in_loop(), Options::default());
    for n in 0..12 {
        assert_eq!(
            run_alu(&m, [[n, 0, 0, 0], Z, Z]),
            switch_model(n),
            "n = {n}"
        );
    }
}

#[test]
fn nested_switch_without_default_and_a_return_inside() {
    let bytes = alu_cs(|p| {
        p.ins("mov", &[r(0, "x"), imm(1)])
            .ins("switch", &[Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x")])
            .ins("case", &[imm(0)])
            .ins("switch", &[Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "y")])
            .ins("case", &[imm(4)])
            .ins("mov", &[r(0, "x"), imm(44)])
            .ins("break", &[])
            .ins("endswitch", &[])
            .ins("iadd", &[r(0, "y"), x(0), imm(1)])
            .ins("break", &[])
            .ins("case", &[imm(9)])
            .ins("store_raw", &[u(0, "x"), imm(0), imm(0x99)])
            .ins("ret", &[])
            .ins("endswitch", &[]);
    });
    let m = module(&bytes, Options::default());
    assert_eq!(run_alu(&m, [[0, 4, 0, 0], Z, Z]), [44, 45]);
    assert_eq!(run_alu(&m, [[0, 5, 0, 0], Z, Z]), [1, 2]);
    assert_eq!(run_alu(&m, [[1, 4, 0, 0], Z, Z]), [1, 0]);
    assert_eq!(run_alu(&m, [[9, 4, 0, 0], Z, Z]), [0x99, 0]);
}

#[test]
fn malformed_switches_are_refused() {
    let twice = alu_cs(|p| {
        p.ins("switch", &[x(0)])
            .ins("case", &[imm(1)])
            .ins("case", &[imm(1)])
            .ins("endswitch", &[]);
    });
    let outside = alu_cs(|p| {
        p.ins("case", &[imm(1)]);
    });
    for b in [twice, outside] {
        match dxbc::air_module(&b, Options::default(), &AirTarget::default()) {
            Err(Fallback::Refused(_)) => {}
            o => panic!("{:?}", o.map(|_| ())),
        }
    }
}

// ---- indexable temps ----

#[test]
fn indexable_temps_clamp_a_register_index_to_the_last_row() {
    let bytes = alu_cs(|p| {
        p.full("dcl_indexable_temp", 0, &[], &[], &[0, 4, 4]);
        p.full("dcl_indexable_temp", 0, &[], &[], &[1, 2, 4]);
        // x0[i] = (i, 10 i, 100 i, 1000 i) for i in 0..4 through a register index
        p.ins("mov", &[r(1, "x"), imm(0)])
            .ins("loop", &[])
            .ins("uge", &[r(2, "x"), x(1), imm(4)])
            .insc("breakc", 0x80, &[x(2)])
            .ins(
                "imul",
                &[
                    Opnd::bare(reg::NULL, &[]),
                    r(2, "yzw"),
                    rs(1, "xxxx"),
                    Opnd::imm([1, 10, 100, 1000]),
                ],
            )
            .ins("mov", &[r(2, "x"), x(1)])
            .ins("mov", &[xreg(0, 0, Some(x(1)), XYZW), rs(2, "xyzw")])
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("endloop", &[])
            // x1[1] = 7 (immediate row), x1 rows are separate from x0
            .ins("mov", &[xreg(1, 1, None, XYZW), imm(7)])
            // r0.x = x0[cb.x + 1].y (clamped), r0.y = x0[2].w + x1[1].z
            .ins(
                "mov",
                &[
                    r(3, "xyzw"),
                    xreg(
                        0,
                        1,
                        Some(Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x")),
                        SWZ_XYZW,
                    ),
                ],
            )
            .ins("mov", &[r(0, "x"), sel(3, "y")])
            .ins(
                "iadd",
                &[
                    r(0, "y"),
                    xreg(0, 2, None, (2, 3)),
                    xreg(1, 1, None, (2, 2)),
                ],
            );
    });
    let m = module(&bytes, Options::default());
    for (k, want) in [(0u32, 10u32), (1, 20), (2, 30), (3, 30), (100, 30), (M, 0)] {
        // M + 1 wraps to row 0
        assert_eq!(
            run_alu(&m, [[k, 0, 0, 0], Z, Z]),
            [want, 2007],
            "row {k} + 1"
        );
    }
}

#[test]
fn indexable_temp_immediate_out_of_range_is_refused() {
    let bytes = alu_cs(|p| {
        p.full("dcl_indexable_temp", 0, &[], &[], &[0, 2, 4]);
        p.ins("mov", &[xreg(0, 5, None, XYZW), imm(1)]);
    });
    assert!(matches!(
        dxbc::air_module(&bytes, Options::default(), &AirTarget::default()),
        Err(Fallback::Refused(_))
    ));
}

// ---- atomics, counters, fences ----

/// cs.rs atomics() without its typed-UAV part, plus atomic_cmp_store and a TGSM
/// compare-exchange: 64 threads on raw u0 (5 words) and u1 (64 words).
fn atomics_shader() -> Vec<u8> {
    cs_with(64, |a| {
        dcl_uav_raw(a, 0);
        dcl_uav_raw(a, 1);
        dcl_tgsm_raw(a, 0, 8);
        a.ins("atomic_iadd", &[u(0, "x"), imm(0), imm(1)])
            .ins("imm_atomic_umax", &[r(0, "x"), u(0, "x"), imm(4), tid("x")])
            .ins("ineg", &[r(1, "x"), tid("x")])
            .ins("atomic_imin", &[u(0, "x"), imm(8), x(1)])
            .ins("iadd", &[r(1, "y"), tid("x"), imm(1000)])
            .ins(
                "imm_atomic_cmp_exch",
                &[r(0, "y"), u(0, "x"), imm(12), tid("x"), sel(1, "y")],
            )
            .ins("imm_atomic_iadd", &[r(0, "z"), u(0, "x"), imm(16), imm(1)])
            .ins("atomic_iadd", &[u(0, "x"), imm(20), imm(1)])
            .ins(
                "imm_atomic_cmp_exch",
                &[r(0, "w"), u(0, "x"), imm(24), imm(0), imm(5)],
            )
            .insc("if", 0, &[tid("x")])
            .ins("store_raw", &[g(0, "x"), imm(4), imm(0)])
            .ins("endif", &[])
            .insc("sync", 3, &[])
            .ins("atomic_cmp_store", &[g(0, "x"), imm(4), tid("x"), imm(77)])
            .ins(
                "imm_atomic_cmp_exch",
                &[r(3, "x"), g(0, "x"), imm(4), imm(77), sel(1, "y")],
            )
            .ins("ishl", &[r(2, "x"), tid("x"), imm(4)])
            .ins("store_raw", &[u(1, "xyzw"), x(2), rs(0, "yzwx")])
            .ins("iadd", &[r(2, "x"), x(2), imm(12)])
            .ins("store_raw", &[u(1, "x"), x(2), x(3)]);
    })
}

#[test]
fn compare_exchange_and_atomics_match_the_msl_path() {
    let m = module(&atomics_shader(), Options::default());
    let (out, trace) = dispatch(
        &m,
        Dispatch {
            threads: 64,
            group: 64,
            buffers: HashMap::from([(0, vec![0; 5]), (1, vec![0; 256]), (30, vec![20, 1024])]),
        },
    );
    // u0: 64 adds; umax(tid) = 63; imin(-tid) = -63; word 3 swapped once by thread 0; 64 adds.
    assert_eq!(out[&0], vec![64, 63, (-63i32) as u32, 1000, 64]);
    for t in 0..64u32 {
        let row = &out[&1][t as usize * 4..t as usize * 4 + 4];
        let cmp = if t == 0 { 0 } else { 1000 };
        // (cmp_exch result, iadd original, out-of-range cmp_exch = 0, TGSM cmp_exch)
        let tg = if t == 0 { 77 } else { 1000 };
        assert_eq!(row, [cmp, t, 0, tg], "thread {t}");
    }
    let cx: Vec<_> = trace
        .iter()
        .filter(|(n, _)| n.contains("cmpxchg"))
        .collect();
    assert!(
        cx.iter()
            .any(|(n, a)| n == "air.atomic.global.cmpxchg.weak.i32"
                && a.len() == 7
                && a[5] == V::I(2))
    );
    assert!(
        cx.iter()
            .any(|(n, a)| n == "air.atomic.local.cmpxchg.weak.i32" && a[5] == V::I(1))
    );
    let add = trace
        .iter()
        .find(|(n, _)| n == "air.atomic.global.add.u.i32")
        .unwrap();
    assert_eq!(
        add.1[2..],
        [V::I(0), V::I(2), V::I(1)],
        "Apple's AIR 2.6-2.8 five-argument form"
    );
}

#[test]
fn append_and_consume_use_the_hidden_counters() {
    // cs.rs append_consume(): each thread consumes one element of u0 and appends it + 1 to u1.
    let bytes = cs_with(64, |a| {
        dcl_uav_structured(a, 0, 4);
        dcl_uav_structured(a, 1, 4);
        a.ins("imm_atomic_consume", &[r(0, "x"), u(0, "x")])
            .ins(
                "ld_structured",
                &[
                    r(1, "x"),
                    x(0),
                    imm(0),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
                ],
            )
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("imm_atomic_alloc", &[r(0, "y"), u(1, "x")])
            .ins("store_structured", &[u(1, "x"), sel(0, "y"), imm(0), x(1)]);
    });
    assert!(matches!(
        dxbc::air_module(&bytes, Options::default(), &AirTarget::default()),
        Err(Fallback::Refused(_))
    ));
    let opts = Options {
        append_consume: true,
        ..Default::default()
    };
    let (m, msl) = dxbc::air_module(&bytes, opts, &AirTarget::default()).unwrap();
    llvm_dis(&m);
    assert_eq!(msl.resources.uav_counters, 0b11);
    let mut locs: Vec<u32> = buffer_locations(&m).into_values().collect();
    locs.sort();
    assert_eq!(locs, [0, 1, 8, 9, 30]);
    let src: Vec<u32> = (0..64).map(|k| k * 3).collect();
    let (out, _) = dispatch(
        &m,
        Dispatch {
            threads: 64,
            group: 64,
            buffers: HashMap::from([
                (0, src),
                (1, vec![0; 64]),
                (8, vec![64]),
                (9, vec![0]),
                (30, vec![256, 256]),
            ]),
        },
    );
    assert_eq!(out[&8], [0]);
    assert_eq!(out[&9], [64]);
    let want: Vec<u32> = (0..64).map(|t| (63 - t) * 3 + 1).collect();
    assert_eq!(out[&1], want);
}

#[test]
fn fence_only_sync_emits_apples_fence() {
    let bytes = alu_cs(|p| {
        p.insc("sync", 2, &[])
            .insc("sync", 8, &[])
            .insc("sync", 4, &[])
            .insc("sync", 0, &[]);
    });
    let m = module(&bytes, Options::default());
    let (_, trace) = dispatch(
        &m,
        Dispatch {
            threads: 1,
            group: 1,
            buffers: HashMap::from([(16, vec![0; 12]), (0, vec![0; 2]), (30, vec![8])]),
        },
    );
    let fences: Vec<Vec<V>> = trace
        .into_iter()
        .filter(|(n, _)| n == "air.atomic.fence")
        .map(|(_, a)| a)
        .collect();
    let f = |a: u64, s: u64| vec![V::I(a), V::I(5), V::I(s)];
    assert_eq!(fences, [f(2, 1), f(1, 2), f(1, 1)]);
}

// ---- corpus census ----

/// With VMMATE_AIR_DXBC_CORPUS set: how many of its compute shaders use each instruction this
/// lane added, and what the front end does with them (a report, printed; the corpus test in
/// dxbc_compute.rs owns the pass/fail rule).
#[test]
fn corpus_census_of_this_lanes_instructions() {
    let Some(root) = std::env::var_os("VMMATE_AIR_DXBC_CORPUS") else {
        println!("SKIP census: VMMATE_AIR_DXBC_CORPUS not set");
        return;
    };
    const OURS: &[&str] = &[
        "switch",
        "dcl_indexable_temp",
        "bfi",
        "ubfe",
        "ibfe",
        "bfrev",
        "countbits",
        "firstbit_hi",
        "firstbit_lo",
        "firstbit_shi",
        "f16tof32",
        "f32tof16",
        "sincos",
        "swapc",
        "imm_atomic_cmp_exch",
        "atomic_cmp_store",
        "imm_atomic_alloc",
        "imm_atomic_consume",
    ];
    let mut files = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(&root)];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "dxbc") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut uses = std::collections::BTreeMap::<&str, u32>::new();
    let mut fences = 0;
    let (mut cs, mut ok) = (0, 0);
    let mut reasons = std::collections::BTreeMap::<String, u32>::new();
    for f in files {
        let bytes = std::fs::read(&f).unwrap();
        let Ok(c) = vmmate_dxbc::Container::parse(&bytes) else {
            continue;
        };
        let Some(prog) = c.program() else { continue };
        if vmmate_dxbc::program_header(prog).map(|h| h.kind) != Some(ShaderKind::Compute) {
            continue;
        }
        cs += 1;
        let ins = vmmate_dxbc::program::decode(prog).unwrap_or_default();
        let names: std::collections::BTreeSet<&str> = ins.iter().map(|i| i.op.name).collect();
        for op in OURS {
            if names.contains(op) {
                *uses.entry(op).or_default() += 1;
            }
        }
        if ins
            .iter()
            .any(|i| i.op.name == "sync" && i.controls & 1 == 0)
        {
            fences += 1;
        }
        let opts = Options {
            append_consume: true,
            ..Default::default()
        };
        match dxbc::translate(&bytes, opts, &AirTarget::default()) {
            Ok(_) => ok += 1,
            Err(e) => *reasons.entry(e.reason().to_string()).or_default() += 1,
        }
    }
    println!("CENSUS compute shaders {cs}; emitted {ok}; fallbacks {reasons:?}");
    println!("CENSUS shaders using this lane's instructions: {uses:?}; fence-only sync {fences}");
}

// ---- review fixes ----

#[test]
fn indexable_temps_start_at_zero() {
    let bytes = alu_cs(|p| {
        p.full("dcl_indexable_temp", 0, &[], &[], &[0, 3, 4]);
        p.ins("mov", &[xreg(0, 1, None, XYZW), imm(5)])
            .ins(
                "mov",
                &[
                    r(0, "x"),
                    xreg(
                        0,
                        0,
                        Some(Opnd::sel1(reg::CONSTANT_BUFFER, &[0, 0], "x")),
                        (2, 0),
                    ),
                ],
            )
            .ins("mov", &[r(0, "y"), xreg(0, 2, None, (2, 1))]);
    });
    let m = module(&bytes, Options::default());
    assert_eq!(
        run_alu(&m, [[0, 0, 0, 0], Z, Z]),
        [0, 0],
        "unwritten rows read 0"
    );
    assert_eq!(run_alu(&m, [[1, 0, 0, 0], Z, Z]), [5, 0]);
}

#[test]
fn counters_outside_u0_u7_are_refused() {
    let bytes = cs_with(1, |a| {
        dcl_uav_structured(a, 9, 4);
        a.ins("imm_atomic_alloc", &[r(0, "x"), u(9, "x")]);
    });
    let opts = Options {
        append_consume: true,
        ..Default::default()
    };
    assert!(matches!(
        dxbc::air_module(&bytes, opts, &AirTarget::default()),
        Err(Fallback::Refused(_))
    ));
}

/// Structured compare-exchange is bounds-checked as the MSL path's address() does it: the index
/// against whole structures and the offset within one, so neither an index x stride that wraps
/// into range nor an offset past the stride reaches memory.
#[test]
fn structured_compare_exchange_checks_index_and_offset_separately() {
    let bytes = cs_with(1, |a| {
        dcl_uav_structured(a, 0, 8);
        dcl_uav_raw(a, 1);
        a.ins(
            "imm_atomic_cmp_exch",
            &[
                r(0, "x"),
                u(0, "x"),
                Opnd::imm([1, 4, 0, 0]),
                imm(0),
                imm(11),
            ],
        )
        .ins(
            "imm_atomic_cmp_exch",
            &[
                r(0, "y"),
                u(0, "x"),
                Opnd::imm([0x2000_0001, 0, 0, 0]),
                imm(7),
                imm(22),
            ],
        )
        .ins(
            "imm_atomic_cmp_exch",
            &[
                r(0, "z"),
                u(0, "x"),
                Opnd::imm([0, 8, 0, 0]),
                imm(7),
                imm(33),
            ],
        )
        .ins("store_raw", &[u(1, "xyz"), imm(0), rs(0, "xyzx")]);
    });
    let m = module(&bytes, Options::default());
    let (out, _) = dispatch(
        &m,
        Dispatch {
            threads: 1,
            group: 1,
            buffers: HashMap::from([
                (0, vec![0, 0, 7, 0, 0, 0, 0, 0]),
                (1, vec![9; 3]),
                (30, vec![32, 12]),
            ]),
        },
    );
    assert_eq!(out[&0], [0, 0, 7, 11, 0, 0, 0, 0]);
    assert_eq!(out[&1], [0, 0, 0]);
}

/// Structured loads, stores and atomics use the same rule: an index x stride that wraps into
/// range, or an offset past the stride, reads 0 and writes nothing.
#[test]
fn structured_loads_stores_and_atomics_check_index_and_offset_separately() {
    let wrap = Opnd::imm([0x2000_0001, 0, 0, 0]);
    let bytes = cs_with(1, |a| {
        dcl_uav_structured(a, 0, 8);
        dcl_uav_raw(a, 1);
        a.ins(
            "ld_structured",
            &[
                r(0, "x"),
                imm(0x2000_0001),
                imm(0),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
            ],
        )
        .ins(
            "ld_structured",
            &[
                r(0, "y"),
                imm(0),
                imm(8),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
            ],
        )
        .ins(
            "ld_structured",
            &[
                r(0, "zw"),
                imm(1),
                imm(4),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxy"),
            ],
        )
        .ins(
            "store_structured",
            &[u(0, "x"), imm(0x2000_0001), imm(0), imm(50)],
        )
        .ins("store_structured", &[u(0, "xy"), imm(0), imm(4), imm(60)])
        .ins("imm_atomic_iadd", &[r(1, "x"), u(0, "x"), wrap, imm(1)])
        .ins(
            "imm_atomic_iadd",
            &[r(1, "y"), u(0, "x"), Opnd::imm([3, 0, 0, 0]), imm(1)],
        )
        .ins("store_raw", &[u(1, "xyzw"), imm(0), rs(0, "xyzw")])
        .ins("store_raw", &[u(1, "xy"), imm(16), rs(1, "xyxx")]);
    });
    let m = module(&bytes, Options::default());
    let (out, _) = dispatch(
        &m,
        Dispatch {
            threads: 1,
            group: 1,
            buffers: HashMap::from([
                (0, vec![10, 11, 12, 13, 14, 15, 16, 17]),
                (1, vec![9; 6]),
                (30, vec![32, 24]),
            ]),
        },
    );
    // the wrapped load and the offset-8 load read 0; (1, 4) reads word 3 and then the
    // out-of-structure word 4 as 0; the wrapped store is dropped, the (0, 4) store writes word
    // 1 and drops its second word; the wrapped atomic returns 0 and the in-range one adds to
    // word 6.
    assert_eq!(out[&1], [0, 0, 13, 0, 0, 16]);
    assert_eq!(out[&0], [10, 60, 12, 13, 14, 15, 17, 17]);
}
