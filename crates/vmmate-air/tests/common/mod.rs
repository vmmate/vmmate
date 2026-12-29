//! Shared by the integration tests: a module that exercises every instruction, constant and
//! metadata form the writer supports, a seeded random module generator, and the LLVM tool finder.

#![allow(dead_code, reason = "each test binary uses a different part")]

use std::path::PathBuf;

use vmmate_air::air::{self, AirTarget};
use vmmate_air::ir::*;

/// Every encoding path at least once, including a non-phi forward reference (block placement
/// order differs from dominance order) and names that need quoting.
pub fn kitchen_sink() -> Module {
    let mut m = air::new_module(&AirTarget::default(), "kitchen \"sink\".metal");
    let (i1, i8t, i16t, i32t, i64t) = (m.i1(), m.i8(), m.i16(), m.i32(), m.i64());
    let (h, f, d) = (m.half(), m.float(), m.double());
    let v4f = m.vector(4, f);
    let v4i = m.vector(4, i32t);
    let pair = m.named_struct("struct.pair", vec![i32t, f], false);
    let arr = m.array(3, i16t);
    let gp = m.ptr(f, 1);
    let void = m.void();

    // globals: constant aggregate with unnamed_addr, a threadgroup array, an external
    let e0 = m.const_int(i16t, -2);
    let e1 = m.const_int(i16t, 7);
    let e2 = m.const_int(i16t, 0x7fff);
    let init = m.const_aggregate(arr, &[e0, e1, e2]);
    let Value::Const(init) = init else {
        unreachable!()
    };
    let table = m.add_global(Global {
        name: "table".into(),
        ty: arr,
        addrspace: 2,
        constant: true,
        init: Some(init),
        linkage: Linkage::Private,
        align: Some(2),
        unnamed_addr: true,
    });
    let pi = m.const_i32(9);
    let pf = m.const_f32(-0.0);
    let pinit = m.const_aggregate(pair, &[pi, pf]);
    let Value::Const(pinit) = pinit else {
        unreachable!()
    };
    let gpair = m.add_global(Global {
        name: "1 odd name".into(),
        ty: pair,
        addrspace: 0,
        constant: false,
        init: Some(pinit),
        linkage: Linkage::Internal,
        align: None,
        unnamed_addr: false,
    });
    let ext = m.add_global(Global {
        name: "ext".into(),
        ty: i64t,
        addrspace: 1,
        constant: false,
        init: None,
        linkage: Linkage::External,
        align: Some(8),
        unnamed_addr: false,
    });
    let tg = air::threadgroup_array(&mut m, "tg", f, 16, 16);

    // declarations
    let sqrt_ty = m.function_type(f, vec![f], false);
    let sqrt = m.declare(
        "air.fast_sqrt.f32",
        sqrt_ty,
        AttrList {
            func: AttrSet::new(vec![
                Attr::Enum(EnumAttr::NoUnwind),
                Attr::Enum(EnumAttr::ReadNone),
                Attr::Str("air-fn".into(), "x=\"1\"".into()),
            ]),
            ret: AttrSet::of(&[EnumAttr::NoUndef]),
            params: vec![AttrSet::of(&[EnumAttr::NoUndef])],
        },
    );
    let va_ty = m.function_type(i32t, vec![i32t], true);
    let va = m.declare("vararg", va_ty, AttrList::default());

    // the function under test
    let fty = m.function_type(void, vec![gp, i32t, v4f, d, h], false);
    let k = m.define(
        "kitchen",
        fty,
        Linkage::External,
        AttrList {
            func: AttrSet::new(vec![Attr::Str("max-work-group-size".into(), "64".into())]),
            ret: AttrSet::default(),
            params: vec![AttrSet::new(vec![
                Attr::Enum(EnumAttr::NoAlias),
                Attr::Int(IntAttr::Dereferenceable, 64),
                Attr::Int(IntAttr::Align, 16),
                Attr::Str("air-buffer-no-alias".into(), String::new()),
            ])],
        },
    );
    let scope_dom = m.md_self_ref(&[]);
    let s = m.md_string("scope \"0\" \u{e9}");
    let scope = m.md_self_ref(&[scope_dom, s]);
    let scopes = m.md_tuple(&[scope]);
    let odd = m.md_distinct(vec![None]);
    let holder = m.md_tuple(&[odd]);
    m.add_named_md("vmmate.null_operand", holder);

    let c = |m: &mut Module, v: i32| m.const_i32(v);
    let (c0, c1, c2, c3, cm1) = (
        c(&mut m, 0),
        c(&mut m, 1),
        c(&mut m, 2),
        c(&mut m, 3),
        c(&mut m, -1),
    );
    let big = m.const_i64(i64::MIN);
    let t = m.const_bool(true);
    let fone = m.const_f32(1.5);
    let dnan = m.const_f64(f64::NAN);
    let hconst = m.const_f16_bits(0x3c00);
    let vconst = {
        let a = m.const_f32(0.1);
        let b = m.const_f32(-2.0);
        let u = m.undef(f);
        let p = m.poison(f);
        m.const_aggregate(v4f, &[a, b, u, p])
    };
    let zero_v4i = m.const_null(v4i);
    let nullp = m.const_null(gp);
    let c64 = m.const_i64(5);
    let c0_64 = m.const_i64(0);

    let mut b = m.builder(k);
    b.set_arg_name(0, "buf");
    b.set_arg_name(1, "1n");
    let entry = b.add_block("entry");
    let later = b.add_block("later");
    let def = b.add_block("def");
    let sw1 = b.add_block("");
    let sw2 = b.add_block("sw two");
    let join = b.add_block("join");
    let dead = b.add_block("dead");

    b.position_at_end(entry);
    let x = b.bin(BinOp::Add, Value::Arg(1), c1, NSW);
    let y = b.bin(BinOp::SDiv, x, c3, EXACT);
    let z = b.bin(BinOp::Shl, y, c2, NUW | NSW);
    let w = b.xor(z, cm1);
    let wu = b.bin(BinOp::URem, w, c3, 0);
    let w64 = b.cast(CastOp::SExt, wu, i64t);
    let w64b = b.add(w64, big);
    let w8 = b.cast(CastOp::Trunc, w64b, i8t);
    let wf = b.cast(CastOp::SiToFp, w8, f);
    let wh = b.cast(CastOp::FpTrunc, wf, h);
    let wh2 = b.fbin(
        BinOp::FAdd,
        wh,
        Value::Arg(4),
        FastMath(FastMath::NNAN | FastMath::NSZ),
    );
    let wd = b.cast(CastOp::FpExt, wh2, d);
    let wd2 = b.fbin(BinOp::FMul, wd, Value::Arg(3), FastMath::FAST);
    let wd3 = b.fbin(BinOp::FSub, wd2, dnan, FastMath::NONE);
    let neg = b.fneg(wd3, FastMath(FastMath::AFN));
    let back = b.cast(CastOp::FpTrunc, neg, f);
    let bits = b.cast(CastOp::BitCast, back, i32t);
    let ui = b.cast(CastOp::FpToUi, back, i32t);
    let si = b.cast(CastOp::FpToSi, back, i16t);
    let si32 = b.cast(CastOp::ZExt, si, i32t);
    let uf = b.cast(CastOp::UiToFp, ui, f);
    let cmp = b.icmp(IntPred::Sge, bits, si32);
    let fcmp = b.fcmp(FloatPred::Uno, uf, fone, FastMath::NONE);
    let both = b.and(cmp, fcmp);
    let sel = b.select(both, uf, fone);
    let call = b.call(
        sqrt,
        &[sel],
        AttrList {
            func: AttrSet::of(&[EnumAttr::NoUnwind]),
            ..Default::default()
        },
        FastMath::FAST,
    );
    b.set_name(call, "root");
    let ve = b.insert_element(Value::Arg(2), call, c0);
    let shuf = b.shuffle(ve, vconst, &[7, 0, 1, 2]);
    let ex = b.extract_element(shuf, c2);
    let vi = b.cast(CastOp::BitCast, shuf, v4i);
    let vcmp = b.icmp(IntPred::Ne, vi, zero_v4i);
    let vsel = b.select(vcmp, shuf, vconst);
    let agg0 = b.m.undef(pair);
    let agg = b.insert_value(agg0, ex, &[1]);
    let first = b.extract_value(agg, &[1]);
    let slot = b.alloca(v4f, 16);
    b.store(vsel, slot, 16, false);
    let reload = b.load(slot, 16, true);
    let lane = b.extract_element(reload, c1);
    let pg = b.gep(true, Value::Arg(0), &[c64]);
    let st = b.load(pg, 4, false);
    let sum = b.fbin(BinOp::FDiv, st, lane, FastMath::NONE);
    let sum2 = b.fbin(BinOp::FRem, sum, first, FastMath::NONE);
    b.store(sum2, pg, 4, false);
    b.attach(st, "noalias", scopes);
    b.attach(st, "alias.scope", scopes);
    let tgp = b.gep(false, tg, &[c0_64, c64]);
    b.store(sum2, tgp, 4, false);
    let tp = b.gep(true, table, &[c0_64, c1]);
    let tv = b.load(tp, 2, false);
    let gfield = b.gep(true, gpair, &[c0, c1]);
    let gfv = b.load(gfield, 4, false);
    let ev = b.load(ext, 8, false);
    let pint = b.cast(CastOp::PtrToInt, Value::Arg(0), i64t);
    let pback = b.cast(CastOp::IntToPtr, pint, gp);
    let generic = b.m.ptr(f, 4);
    let pcast = b.cast(CastOp::AddrSpaceCast, pback, generic);
    let pnull = b.icmp(IntPred::Eq, pback, nullp);
    let _ = (tv, gfv, ev, pcast, pnull, hconst, t);
    let vr = b.call(va, &[x, c1, x], AttrList::default(), FastMath::NONE);
    // jump over "later" to "def", which defines a value that "later" (placed earlier) uses
    b.br(def);

    b.position_at_end(def);
    let fwd = b.mul(vr, x);
    b.switch(fwd, sw1, &[(1, sw2), (-7, later)]);

    b.position_at_end(later);
    let usef = b.add(fwd, c1);
    b.br(join);

    b.position_at_end(sw1);
    b.br(join);

    b.position_at_end(sw2);
    b.br(join);

    b.position_at_end(join);
    let p = b.phi(i32t);
    b.add_incoming(p, usef, later);
    b.add_incoming(p, c0, sw1);
    b.add_incoming(p, fwd, sw2);
    let cond = b.icmp(IntPred::Ugt, p, c2);
    b.cond_br(cond, dead, dead);

    b.position_at_end(dead);
    let pb = b.phi(i1);
    b.add_incoming(pb, cond, join);
    b.add_incoming(pb, cond, join);
    b.unreachable();
    m
}

/// A seeded xorshift generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A random kernel: integer and float arithmetic over buffer loads, a diamond with phis, a loop,
/// stores back. Different seeds give different value orders, constants and shapes.
pub fn random_module(seed: u64) -> Module {
    let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut m = air::new_module(&AirTarget::default(), "random.metal");
    let i32t = m.i32();
    let f = m.float();
    let v4f = m.vector(4, f);
    let pi = m.ptr(i32t, 1);
    let pf = m.ptr(v4f, 1);
    let void = m.void();
    let fty = m.function_type(void, vec![pi, pf, i32t], false);
    let k = m.define(
        &format!("rand{seed}"),
        fty,
        Linkage::External,
        AttrList::default(),
    );
    let nconst = 2 + r.below(6) as i32;
    let ints: Vec<Value> = (0..nconst)
        .map(|_| {
            let v = r.next() as i32 >> r.below(31);
            m.const_i32(v)
        })
        .collect();
    let floats: Vec<Value> = (0..nconst)
        .map(|_| {
            let v = (r.next() as i32) as f32 / 1024.0;
            m.const_f32(v)
        })
        .collect();
    let zero = m.const_i32(0);
    let zero64 = m.const_i64(0);
    let mut b = m.builder(k);
    let entry = b.add_block("entry");
    let left = b.add_block("left");
    let right = b.add_block("right");
    let merge = b.add_block("merge");
    let lp = b.add_block("loop");
    let out = b.add_block("out");
    b.position_at_end(entry);
    let mut iv: Vec<Value> = vec![Value::Arg(2)];
    iv.extend(ints.iter().copied());
    let p0 = b.gep(true, Value::Arg(0), &[zero64]);
    iv.push(b.load(p0, 4, false));
    let pv = b.gep(true, Value::Arg(1), &[zero64]);
    let mut fv: Vec<Value> = vec![b.load(pv, 16, false)];
    let ops = [
        BinOp::Add,
        BinOp::Sub,
        BinOp::Mul,
        BinOp::And,
        BinOp::Or,
        BinOp::Xor,
        BinOp::Shl,
        BinOp::LShr,
        BinOp::AShr,
    ];
    let fops = [BinOp::FAdd, BinOp::FSub, BinOp::FMul];
    let steps = 3 + r.below(20);
    for _ in 0..steps {
        match r.below(4) {
            0 | 1 => {
                let a = iv[r.below(iv.len() as u64) as usize];
                let c = iv[r.below(iv.len() as u64) as usize];
                let op = ops[r.below(ops.len() as u64) as usize];
                iv.push(b.bin(op, a, c, 0));
            }
            2 => {
                let a = fv[r.below(fv.len() as u64) as usize];
                let c = fv[r.below(fv.len() as u64) as usize];
                let op = fops[r.below(fops.len() as u64) as usize];
                fv.push(b.fbin(op, a, c, FastMath(r.below(256) as u8 & 0xfe)));
            }
            _ => {
                let s = floats[r.below(floats.len() as u64) as usize];
                let lane = r.below(4) as i32;
                let lv = b.m.const_i32(lane);
                let a = fv[r.below(fv.len() as u64) as usize];
                fv.push(b.insert_element(a, s, lv));
            }
        }
    }
    let c = b.icmp(IntPred::Slt, iv[iv.len() - 1], zero);
    b.cond_br(c, left, right);
    b.position_at_end(left);
    let l = b.add(iv[1], iv[iv.len() - 1]);
    b.br(merge);
    b.position_at_end(right);
    let rr = b.sub(iv[iv.len() - 1], iv[1]);
    b.br(merge);
    b.position_at_end(merge);
    let ph = b.phi(i32t);
    b.add_incoming(ph, l, left);
    b.add_incoming(ph, rr, right);
    b.br(lp);
    b.position_at_end(lp);
    let n = b.phi(i32t);
    let acc = b.phi(v4f);
    b.add_incoming(n, ph, merge);
    b.add_incoming(acc, fv[fv.len() - 1], merge);
    let one = b.m.const_i32(1);
    let n2 = b.lshr(n, one);
    let acc2 = b.fbin(BinOp::FAdd, acc, fv[0], FastMath::NONE);
    b.add_incoming(n, n2, lp);
    b.add_incoming(acc, acc2, lp);
    let done = b.icmp(IntPred::Eq, n2, zero);
    b.cond_br(done, out, lp);
    b.position_at_end(out);
    b.store(ph, p0, 4, false);
    b.store(acc2, pv, 16, false);
    b.ret(None);
    m
}

/// LLVM 15 tools: the directory in VMMATE_AIR_LLVM15 (llvm-as, llvm-dis, llvm-bcanalyzer), or
/// llvm-*-15 on PATH. None when absent: the tests print a SKIP line.
pub struct Llvm {
    pub as_: PathBuf,
    pub dis: PathBuf,
    pub bcanalyzer: PathBuf,
}

pub fn llvm15() -> Option<Llvm> {
    if let Some(dir) = std::env::var_os("VMMATE_AIR_LLVM15") {
        let dir = PathBuf::from(dir);
        let l = Llvm {
            as_: dir.join("llvm-as"),
            dis: dir.join("llvm-dis"),
            bcanalyzer: dir.join("llvm-bcanalyzer"),
        };
        return l.dis.exists().then_some(l);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let l = Llvm {
            as_: dir.join("llvm-as-15"),
            dis: dir.join("llvm-dis-15"),
            bcanalyzer: dir.join("llvm-bcanalyzer-15"),
        };
        if l.dis.exists() && l.as_.exists() {
            return Some(l);
        }
    }
    None
}

/// A newer llvm-dis (opaque-pointer LLVM, e.g. 18): it must still read our typed bitcode.
pub fn llvm_dis_new() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VMMATE_AIR_LLVM_DIS_NEW") {
        return Some(PathBuf::from(p));
    }
    [
        "/usr/lib/llvm-18/bin/llvm-dis",
        "/usr/lib/llvm-19/bin/llvm-dis",
        "/usr/lib/llvm-20/bin/llvm-dis",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.exists())
}
