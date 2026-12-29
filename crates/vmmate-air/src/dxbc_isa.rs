//! The rest of the SM5 instruction set for the DXBC compute front end (BET-SHADER C2):
//! switch/case, indexable temps (x#[]), the bit-field ops, f16 conversions,
//! sincos and swapc, compare-exchange atomics, append/consume counters and fence-only sync.
//!
//! Every lowering keeps the MSL path's result bit for bit (vmmate-dxbc msl/mod.rs and
//! msl/memory.rs are the reference; tests/dxbc_isa.rs runs both semantics side by side), and
//! every intrinsic name and argument list is the AIR form of the same operation in
//! that MSL.

use super::*;
use crate::ir::{Attr, AttrSet, BlockId, IntAttr};

/// air.atomic.* memory scopes.
const SCOPE_THREADGROUP: i32 = 1;
const SCOPE_DEVICE: i32 = 2;
/// memory_order_seq_cst in air.atomic.fence.
const ORDER_SEQ_CST: i32 = 5;

/// An open switch: its head block ends in the LLVM switch once every label is known.
pub(super) struct SwitchFrame {
    pub head: BlockId,
    pub sel: Value,
    pub snapshot: Vec<Value>,
    pub entry_live: bool,
    pub cases: Vec<(i64, BlockId)>,
    pub default: Option<BlockId>,
    pub exit: BlockId,
    pub breaks: Vec<(BlockId, Vec<Value>)>,
}

impl Tx<'_> {
    /// Private memory in the entry block: one [n x [4 x i32]] per x#, zeroed as the MSL path's
    /// `float4 x#[n] = {}` is (Apple lowers that to llvm.memset), and the expected-value slot of
    /// compare-exchange.
    pub(super) fn alloc_locals(&mut self) {
        let i32t = self.i32t;
        let row = self.b.m.array(4, i32t);
        let xs: Vec<(u32, u32)> = self.d.indexable.iter().map(|(&n, &l)| (n, l)).collect();
        for (n, len) in xs {
            let ty = self.b.m.array(u64::from(len), row);
            let p = self.b.alloca(ty, 16);
            self.memset_zero(p, u64::from(len) * 16);
            self.xregs.insert(n, (p, len));
        }
        if self.d.cmpxchg {
            self.scratch = Some(self.b.alloca(i32t, 4));
        }
    }

    /// llvm.memset(p, 0, bytes) on private memory.
    fn memset_zero(&mut self, p: Value, bytes: u64) {
        let (i8t, i64t, i1, void) = (self.b.m.i8(), self.i64t, self.b.m.i1(), self.b.m.void());
        let i8p = self.b.m.ptr(i8t, 0);
        let fty = self
            .b
            .m
            .function_type(void, vec![i8p, i8t, i64t, i1], false);
        let attrs = AttrList {
            func: AttrSet::of(&[
                EnumAttr::ArgMemOnly,
                EnumAttr::MustProgress,
                EnumAttr::NoFree,
                EnumAttr::NoSync,
                EnumAttr::NoUnwind,
                EnumAttr::WillReturn,
            ]),
            params: vec![
                AttrSet::of(&[EnumAttr::NoCapture, EnumAttr::WriteOnly]),
                AttrSet::default(),
                AttrSet::default(),
                AttrSet::of(&[EnumAttr::ImmArg]),
            ],
            ..Default::default()
        };
        let f = self.b.m.declare("llvm.memset.p0i8.i64", fty, attrs);
        let dst = self.b.cast(CastOp::BitCast, p, i8p);
        let zero = self.b.m.const_int(i8t, 0);
        let n = self.b.m.const_i64(bytes as i64);
        let vol = self.b.m.const_bool(false);
        let call_attrs = AttrList {
            params: vec![AttrSet::new(vec![Attr::Int(IntAttr::Align, 16)])],
            ..Default::default()
        };
        self.b
            .call(f, &[dst, zero, n, vol], call_attrs, FastMath::NONE);
    }

    /// Word k of a raw (byte address a) or structured (index a, byte offset off) access and
    /// whether it is in bounds, as the MSL path's address() checks it: raw words below the
    /// memory's size; structured, the index below the number of whole structures and the
    /// offset's word below the stride's (so index x stride never wraps back into range).
    /// nw is the memory's size in words (Tx::words).
    pub(super) fn mem_word(
        &mut self,
        nw: Value,
        stride: u32,
        a: Value,
        off: Value,
        k: u32,
    ) -> (Value, Value) {
        let (two, kk) = (self.c32(2), self.c32(k));
        if stride == 0 {
            let w0 = self.b.bin(BinOp::LShr, a, two, 0);
            let w = self.b.add(w0, kk);
            let inb = self.b.icmp(IntPred::Ult, w, nw);
            return (w, inb);
        }
        let sw = self.c32((stride / 4).max(1));
        let so = self.b.bin(BinOp::LShr, off, two, 0);
        let so = self.b.add(so, kk);
        let structs = self.b.bin(BinOp::UDiv, nw, sw, 0);
        let si_ok = self.b.icmp(IntPred::Ult, a, structs);
        let so_ok = self.b.icmp(IntPred::Ult, so, sw);
        let inb = self.b.and(si_ok, so_ok);
        let base = self.b.mul(a, sw);
        (self.b.add(base, so), inb)
    }

    /// Pointers to the four components of the row an x# operand names. A register index is
    /// clamped to the last row, as the MSL path's bounded() does; an immediate out of range is
    /// refused (the MSL translator refuses it too).
    fn x_row(&mut self, o: &Operand) -> R<[Value; 4]> {
        let n = imm_index(o, 0)?;
        let Some(&(p, len)) = self.xregs.get(&n) else {
            return Err(Fallback::Refused(format!("x{n} not declared")));
        };
        let row = match o.indices.get(1) {
            None => self.c32(0),
            Some(ix) => match &ix.rel {
                None if ix.imm < u64::from(len) => self.c32(ix.imm as u32),
                None => return Err(Fallback::Refused(format!("x{n}[{}] out of range", ix.imm))),
                Some(rel) => {
                    let r = self.src_i(rel)?[0];
                    let base = self.c32(ix.imm as u32);
                    let i = self.b.add(r, base);
                    let last = self.c32(len - 1);
                    self.pick(IntPred::Ult, i, last)
                }
            },
        };
        let row = self.idx64(row);
        let z = self.b.m.const_i64(0);
        let mut out = [z; 4];
        for (c, v) in out.iter_mut().enumerate() {
            let k = self.b.m.const_i64(c as i64);
            *v = self.b.gep(true, p, &[z, row, k]);
        }
        Ok(out)
    }

    pub(super) fn x_lanes(&mut self, o: &Operand) -> R<[Value; 4]> {
        let ptrs = self.x_row(o)?;
        Ok(ptrs.map(|p| self.b.load(p, 4, false)))
    }

    pub(super) fn x_write(&mut self, o: &Operand, c: usize, bits: Value) -> R<()> {
        let p = self.x_row(o)?[c];
        self.b.store(bits, p, 4, false);
        Ok(())
    }

    // ---- switch ----

    pub(super) fn switch_begin(&mut self, i: &Instruction) -> R<()> {
        let sel = self.src_i(operand(i, 0)?)?[0];
        let head = self.cur();
        let exit = self.new_block();
        self.frames.push(Frame::Switch(Box::new(SwitchFrame {
            head,
            sel,
            snapshot: self.regs.clone(),
            entry_live: self.live,
            cases: Vec::new(),
            default: None,
            exit,
            breaks: Vec::new(),
        })));
        self.go_dead();
        Ok(())
    }

    /// case or default: a block reached from the head and, when the previous label's body
    /// falls through, from there.
    pub(super) fn switch_label(&mut self, i: &Instruction) -> R<()> {
        let value = if i.op.name == "case" {
            let o = operand(i, 0)?;
            match (o.ty, o.imm.as_slice()) {
                (reg::IMMEDIATE32, [v, ..]) => Some(i64::from(*v as i32)),
                _ => return Err(Fallback::Refused("case without an immediate value".into())),
            }
        } else {
            None
        };
        let blk = self.new_block();
        let (cur, live, regs) = (self.cur(), self.live, self.regs.clone());
        let Some(Frame::Switch(s)) = self.frames.last_mut() else {
            return Err(Fallback::Refused(format!("{} outside a switch", i.op.name)));
        };
        match value {
            Some(v) if s.cases.iter().any(|c| c.0 == v) => {
                return Err(Fallback::Refused(format!("case {v} twice")));
            }
            Some(v) => s.cases.push((v, blk)),
            None if s.default.is_some() => {
                return Err(Fallback::Refused("two defaults".into()));
            }
            None => s.default = Some(blk),
        }
        let mut ends = Vec::new();
        if s.entry_live {
            ends.push((s.head, s.snapshot.clone()));
        }
        let snapshot = s.snapshot.clone();
        if live {
            self.b.br(blk);
            ends.push((cur, regs));
        } else {
            self.b.unreachable();
        }
        self.goto(blk);
        if ends.is_empty() {
            self.regs = snapshot;
            self.live = false;
        } else {
            self.merge(&ends);
            self.live = true;
        }
        Ok(())
    }

    pub(super) fn switch_end(&mut self) -> R<()> {
        let (cur, live, regs) = (self.cur(), self.live, self.regs.clone());
        let Some(Frame::Switch(s)) = self.frames.pop() else {
            return Err(Fallback::Refused("endswitch without switch".into()));
        };
        let s = *s;
        let mut ends = s.breaks;
        if live {
            self.b.br(s.exit);
            ends.push((cur, regs));
        } else {
            self.b.unreachable();
        }
        self.goto(s.head);
        if s.entry_live {
            self.b.switch(s.sel, s.default.unwrap_or(s.exit), &s.cases);
            if s.default.is_none() {
                ends.push((s.head, s.snapshot.clone()));
            }
        } else {
            self.b.unreachable();
        }
        self.goto(s.exit);
        if ends.is_empty() {
            self.regs = s.snapshot;
            self.live = false;
        } else {
            self.merge(&ends);
            self.live = true;
        }
        Ok(())
    }

    // ---- bit fields ----

    pub(super) fn u32_intrin(&mut self, name: &str, args: &[Value]) -> Value {
        let t = self.i32t;
        self.intrin(name, t, args, true)
    }

    /// clz / ctz with a defined result for 0 (the i1 false Apple passes).
    fn count_zeros(&mut self, name: &str, a: Value) -> Value {
        let f = self.b.m.const_bool(false);
        self.u32_intrin(name, &[a, f])
    }

    /// x == 0 ? 0xffffffff : v
    fn none_if_zero(&mut self, x: Value, v: Value) -> Value {
        let (zero, ones) = (self.c32(0), self.c32(u32::MAX));
        let z = self.b.icmp(IntPred::Eq, x, zero);
        self.b.select(z, ones, v)
    }

    pub(super) fn firstbit(&mut self, i: &Instruction) -> R<()> {
        let name = i.op.name;
        self.map_i(i, 0, 1, 1, |t, a| {
            let x = match name {
                "firstbit_shi" => {
                    let s = t.c32(31);
                    let sign = t.b.bin(BinOp::AShr, a[0], s, 0);
                    t.b.xor(a[0], sign)
                }
                _ => a[0],
            };
            let n = if name == "firstbit_lo" {
                t.count_zeros("air.ctz.i32", x)
            } else {
                t.count_zeros("air.clz.i32", x)
            };
            t.none_if_zero(x, n)
        })
    }

    /// ubfe / ibfe dst, width, offset, src: width 0 gives 0; width + offset < 32 the field;
    /// otherwise src >> offset.
    pub(super) fn bfe(&mut self, i: &Instruction) -> R<()> {
        let shr = if i.op.name == "ubfe" {
            BinOp::LShr
        } else {
            BinOp::AShr
        };
        self.map_i(i, 0, 1, 3, |t, a| {
            let m31 = t.c32(31);
            let (w, o, x) = (t.b.and(a[0], m31), t.b.and(a[1], m31), a[2]);
            let c32 = t.c32(32);
            let lw = t.b.sub(c32, w);
            let l = t.b.sub(lw, o);
            let l = t.b.and(l, m31);
            let r = t.b.and(lw, m31);
            let up = t.b.shl(x, l);
            let field = t.b.bin(shr, up, r, 0);
            let plain = t.b.bin(shr, x, o, 0);
            let wo = t.b.add(w, o);
            let fits = t.b.icmp(IntPred::Ult, wo, c32);
            let v = t.b.select(fits, field, plain);
            let zero = t.c32(0);
            let w0 = t.b.icmp(IntPred::Eq, w, zero);
            t.b.select(w0, zero, v)
        })
    }

    /// bfi dst, width, offset, insert, base.
    pub(super) fn bfi(&mut self, i: &Instruction) -> R<()> {
        self.map_i(i, 0, 1, 4, |t, a| {
            let (m31, one, ones) = (t.c32(31), t.c32(1), t.c32(u32::MAX));
            let o = t.b.and(a[1], m31);
            let w = t.b.and(a[0], m31);
            let bit = t.b.shl(one, w);
            let low = t.b.sub(bit, one);
            let mask = t.b.shl(low, o);
            let ins = t.b.shl(a[2], o);
            let ins = t.b.and(ins, mask);
            let keep = t.b.xor(mask, ones);
            let base = t.b.and(a[3], keep);
            t.b.or(ins, base)
        })
    }

    // ---- f16 ----

    /// f32tof16: the half's bits in the low 16 bits (round to nearest even, as MSL's half(f)).
    pub(super) fn f32tof16(&mut self, i: &Instruction) -> R<()> {
        let s = self.src_f(operand(i, 1)?)?;
        let dst = operand(i, 0)?;
        let (half, i16t, i32t) = (self.b.m.half(), self.b.m.i16(), self.i32t);
        for (c, &x) in s.iter().enumerate() {
            if dst_mask(dst) & (1 << c) != 0 {
                let h = self.b.cast(CastOp::FpTrunc, x, half);
                let b = self.b.cast(CastOp::BitCast, h, i16t);
                let v = self.b.cast(CastOp::ZExt, b, i32t);
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    /// f16tof32: the half in the low 16 bits, widened.
    pub(super) fn f16tof32(&mut self, i: &Instruction) -> R<()> {
        let s = self.src_i(operand(i, 1)?)?;
        let dst = operand(i, 0)?;
        let (half, i16t, f32t) = (self.b.m.half(), self.b.m.i16(), self.f32t);
        for (c, &x) in s.iter().enumerate() {
            if dst_mask(dst) & (1 << c) != 0 {
                let b = self.b.cast(CastOp::Trunc, x, i16t);
                let h = self.b.cast(CastOp::BitCast, b, half);
                let v = self.b.cast(CastOp::FpExt, h, f32t);
                self.write_f(dst, c, v, i.saturate)?;
            }
        }
        Ok(())
    }

    // ---- two results ----

    /// sincos dst_sin, dst_cos, src (either destination may be null).
    pub(super) fn sincos(&mut self, i: &Instruction) -> R<()> {
        let s = self.src_f(operand(i, 2)?)?;
        for (k, name) in [(0, "air.fast_sin.f32"), (1, "air.fast_cos.f32")] {
            let dst = operand(i, k)?;
            if dst.ty == reg::NULL {
                continue;
            }
            for (c, &x) in s.iter().enumerate() {
                if dst_mask(dst) & (1 << c) != 0 {
                    let v = self.ff(name, &[x]);
                    self.write_f(dst, c, v, i.saturate)?;
                }
            }
        }
        Ok(())
    }

    /// swapc dst0, dst1, cond, a, b: dst0 = cond ? b : a, dst1 = cond ? a : b.
    pub(super) fn swapc(&mut self, i: &Instruction) -> R<()> {
        let cond = self.src_i(operand(i, 2)?)?;
        let a = self.src_bits(operand(i, 3)?)?;
        let b = self.src_bits(operand(i, 4)?)?;
        let zero = self.c32(0);
        let mut sel = [zero; 4];
        for (c, s) in sel.iter_mut().enumerate() {
            *s = self.b.icmp(IntPred::Ne, cond[c], zero);
        }
        for (k, (x, y)) in [(0, (b, a)), (1, (a, b))] {
            let dst = operand(i, k)?;
            for c in 0..4 {
                if dst_mask(dst) & (1 << c) != 0 {
                    let v = self.b.select(sel[c], x[c], y[c]);
                    if i.saturate {
                        let f = self.f_of(v);
                        self.write_f(dst, c, f, true)?;
                    } else {
                        self.write(dst, c, v)?;
                    }
                }
            }
        }
        Ok(())
    }

    // ---- atomics ----

    /// imm_atomic_cmp_exch dst, mem, addr, cmp, val and atomic_cmp_store mem, addr, cmp, val:
    /// the MSL path's weak compare-exchange loop, which retries while the exchange failed and
    /// the value read still equals cmp; dst gets the value read (0 when out of range).
    pub(super) fn cmp_exch(&mut self, i: &Instruction) -> R<()> {
        let imm = i.op.name.starts_with("imm_");
        let base = usize::from(imm);
        if self.typed_uav_operand(operand(i, base)?) {
            return unsupported("compare-exchange on a typed UAV");
        }
        let (mem, stride) = self.mem(operand(i, base)?)?;
        if matches!(mem, Mem::Srv(_) | Mem::SrvTex(_)) {
            return Err(Fallback::Refused("atomic on an SRV".into()));
        }
        let addr = self.src_i(operand(i, base + 1)?)?;
        let cmp = self.src_i(operand(i, base + 2)?)?[0];
        let val = self.src_i(operand(i, base + 3)?)?[0];
        let Some(slot) = self.scratch else {
            return Err(Fallback::Internal("no compare-exchange slot".into()));
        };
        let nw = self.words(mem)?;
        let (w, inb) = self.mem_word(nw, stride, addr[0], addr[1], 0);
        let old = self.guarded(inb, |t| {
            let p = t.word_ptr(mem, w)?;
            let (space, scope) = match mem {
                Mem::Uav(_) => ("global", SCOPE_DEVICE),
                Mem::Tgsm(_) => ("local", SCOPE_THREADGROUP),
                Mem::Srv(_) | Mem::SrvTex(_) => {
                    return Err(Fallback::Refused("atomic on an SRV".into()));
                }
            };
            let (pt, st, i32t, i1) = (t.b.ty_of(p), t.b.ty_of(slot), t.i32t, t.b.m.i1());
            let fty =
                t.b.m
                    .function_type(i32t, vec![pt, st, i32t, i32t, i32t, i32t, i1], false);
            let attrs = AttrList {
                func: crate::ir::AttrSet::of(&[EnumAttr::NoUnwind, EnumAttr::WillReturn]),
                params: vec![
                    crate::ir::AttrSet::of(&[EnumAttr::NoCapture]),
                    crate::ir::AttrSet::of(&[EnumAttr::NoCapture]),
                ],
                ..Default::default()
            };
            let f =
                t.b.m
                    .declare(&format!("air.atomic.{space}.cmpxchg.weak.i32"), fty, attrs);
            let (body, done) = (t.new_block(), t.new_block());
            t.b.br(body);
            t.goto(body);
            t.b.store(cmp, slot, 4, false);
            let z = t.b.m.const_i32(0);
            let sc = t.b.m.const_i32(scope);
            let vol = t.b.m.const_bool(true);
            let got = t.b.call(
                f,
                &[p, slot, val, z, z, sc, vol],
                AttrList::default(),
                FastMath::NONE,
            );
            let failed = t.b.icmp(IntPred::Ne, cmp, got);
            let seen = t.b.load(slot, 4, false);
            let same = t.b.icmp(IntPred::Eq, seen, cmp);
            let f1 = t.b.m.const_bool(false);
            let again = t.b.select(failed, same, f1);
            t.b.cond_br(again, body, done);
            t.goto(done);
            Ok(Some(seen))
        })?;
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

    /// imm_atomic_alloc / imm_atomic_consume dst, u#: the hidden counter at
    /// buffer(UAV_COUNTER_SLOT_BASE + #). alloc returns the count before its increment,
    /// consume the count after its decrement.
    pub(super) fn counter(&mut self, i: &Instruction) -> R<()> {
        let o = operand(i, 1)?;
        let n = imm_index(o, 0)?;
        let Some(&arg) = self.counter_arg.get(&n) else {
            return Err(Fallback::Refused(format!("{} target u{n}", i.op.name)));
        };
        let p = self.b.arg(arg);
        let one = self.c32(1);
        let v = if i.op.name == "imm_atomic_alloc" {
            air::atomic_rmw_i32(&mut self.b, AtomicOp::Add, p, one)
        } else {
            let old = air::atomic_rmw_i32(&mut self.b, AtomicOp::Sub, p, one);
            self.b.sub(old, one)
        };
        let dst = operand(i, 0)?;
        for c in 0..4 {
            if dst_mask(dst) & (1 << c) != 0 {
                self.write(dst, c, v)?;
            }
        }
        Ok(())
    }

    /// sync without the thread group flag: atomic_thread_fence(flags, seq_cst, scope) as the
    /// MSL path writes it, device scope when the UAV-global flag is set.
    pub(super) fn fence(&mut self, f: u32) {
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
        if flags == air::MEM_NONE {
            return;
        }
        let scope = if f & 8 != 0 {
            SCOPE_DEVICE
        } else {
            SCOPE_THREADGROUP
        };
        let void = self.b.m.void();
        let args = [
            self.c32(flags),
            self.b.m.const_i32(ORDER_SEQ_CST),
            self.b.m.const_i32(scope),
        ];
        self.intrin("air.atomic.fence", void, &args, false);
    }
}
