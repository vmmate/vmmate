//! VEX-encoded instructions: AVX, AVX2, FMA3, F16C, BMI1/BMI2 (decode/vex.rs).
//!
//! A VEX form of a legacy SSE operation is that operation in each 128-bit lane with the vvvv
//! register's lane as the destination's old value ([`Inst::vex`]). Those run through the legacy
//! executor itself ([`legacy`]: a copy of the state whose XMM1/XMM2/XMM0 hold the lane's
//! operands), so they share its exact NaN, flag and conversion rules. What differs is done
//! here: VEX memory operands need no alignment (only VMOVAPS/APD/DQA/NTxx do, 32 bytes for 256
//! bits), memory is read whole before any register changes, VEX.128 writes zero the
//! destination's upper YMM half, and the cross-lane AVX/AVX2 operations, FMA, F16C, gathers
//! and BMI are computed directly.
//!
//! Written from the Intel SDM vol. 2 operation sections.

use super::*;
use crate::decode::{FmaK, Vx};

/// Whether CPUID reports the AVX family (AVX, AVX2, FMA, F16C, BMI1/2, XSAVE/OSXSAVE): the
/// process's CPUID profile ([`crate::cpuid::profile`]; `VMMATE_X86_AVX=0` or
/// `VMMATE_X86_CPUID=sse42` hide it). The instructions execute either way.
pub fn reported() -> bool {
    crate::cpuid::table().topology
}

/// A YMM value: the low and high 128-bit lanes.
type Y = [[u64; 2]; 2];

fn yget(c: &CpuState, n: u8) -> Y {
    [c.xmm[n as usize & 15], c.ymmh[n as usize & 15]]
}

/// Write register `n`: both lanes for VEX.256, else the low one with the upper half zeroed.
fn put(c: &mut CpuState, i: &Inst, n: u8, r: Y) {
    let n = n as usize & 15;
    c.xmm[n] = r[0];
    c.ymmh[n] = if i.vex == 2 { r[1] } else { [0, 0] };
}

/// Write register `n` as a 128-bit result (upper half zeroed).
fn put128(c: &mut CpuState, n: u8, r: [u64; 2]) {
    let n = n as usize & 15;
    c.xmm[n] = r;
    c.ymmh[n] = [0, 0];
}

/// The address of a 256-bit operand's upper half: the displacement plus 16, wrapped like the
/// operand's own address (32-bit address arithmetic), as the JIT computes it.
fn ea_hi(c: &CpuState, m: &Mem) -> u64 {
    ea(
        c,
        &Mem {
            disp: m.disp.wrapping_add(16),
            ..*m
        },
    )
}

fn vlen(i: &Inst) -> u64 {
    if i.vex == 2 { 32 } else { 16 }
}

/// A vector source: a register (both lanes) or memory (`m.size` bytes, zero-extended; read
/// whole before anything is written). `align`: the alignment memory must have (0: none).
unsafe fn vget(c: &CpuState, o: &Operand, align: u64) -> Result<Y, Fault> {
    Ok(match *o {
        Operand::Xmm(n) => yget(c, n),
        Operand::Mem(ref m) => {
            let a = ea(c, m);
            if align != 0 && !a.is_multiple_of(align) {
                return Err(Fault::GeneralProtection);
            }
            // SAFETY: the operand's 16 or 32 bytes at `a`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
            unsafe {
                match m.size {
                    32 => [mem::read128(a), mem::read128(ea_hi(c, m))],
                    16 => [mem::read128(a), [0, 0]],
                    s => [[mem::read(a, s), 0], [0, 0]],
                }
            }
        }
        _ => [[0, 0]; 2],
    })
}

/// Run the legacy form of `op` on a copy of the state with XMM1 = `a` (the destination's old
/// value), XMM2 = `b` and XMM0 = `x0`; `src` is the legacy source operand (XMM2 or an operand
/// passed through: a GPR, an immediate, memory of at most 8 bytes), `third` its third operand.
/// Returns the copy: its XMM1, GPRs, flags and MXCSR are the results.
#[allow(
    clippy::too_many_arguments,
    reason = "the legacy SSE path needs the state, both sources, the operand forms and the immediate"
)]
unsafe fn legacy(
    c: &CpuState,
    op: Op,
    size: u8,
    d: Operand,
    a: [u64; 2],
    src: Operand,
    b: [u64; 2],
    third: Operand,
    x0: [u64; 2],
) -> Result<CpuState, Fault> {
    let mut t = c.clone();
    t.xmm[0] = x0;
    t.xmm[1] = a;
    t.xmm[2] = b;
    let li = Inst {
        op,
        len: 0,
        size,
        ops: [d, src, third],
        cc: 0,
        rep: Rep::None,
        lock: false,
        target: 0,
        vex: 0,
        vreg: 0,
        riprel: false,
        addr_ovr: false,
        seg: crate::decode::Seg::None,
    };
    // SAFETY: `li` names XMM registers of the copy `t` or the caller's memory operand, under this
    // fn's contract (see `step`)
    unsafe { exec_sse(&mut t, &li)? };
    Ok(t)
}

/// Execute a VEX-encoded instruction (`i.vex != 0`).
pub(super) unsafe fn exec(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let [d, s, third] = i.ops;
    let imm = if let Operand::Imm(v) = third {
        v as u8
    } else {
        0
    };
    let nl = if i.vex == 2 { 2 } else { 1 };
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match i.op {
            Op::MovX { .. } | Op::Vx(Vx::Lddqu) => {
                let aligned = matches!(i.op, Op::MovX { aligned: true });
                let al = if aligned { vlen(i) } else { 0 };
                match d {
                    Operand::Mem(m) => {
                        let a = ea(c, &m);
                        if al != 0 && !a.is_multiple_of(al) {
                            return Err(Fault::GeneralProtection);
                        }
                        let v = vget(c, &s, 0)?;
                        mem::write128(a, v[0]);
                        if i.vex == 2 {
                            mem::write128(ea_hi(c, &m), v[1]);
                        }
                    }
                    Operand::Xmm(n) => {
                        let v = vget(c, &s, al)?;
                        put(c, i, n, v);
                    }
                    _ => return Err(Fault::InvalidOpcode),
                }
            }
            Op::Vzero(all) => {
                let nx = if c.bits32 == 1 { 8 } else { 16 };
                for r in 0..nx {
                    c.ymmh[r] = [0, 0];
                    if all {
                        c.xmm[r] = [0, 0];
                    }
                }
            }
            Op::Ldmxcsr => {
                let Operand::Mem(m) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let v = mem::read(ea(c, &m), 4) as u32;
                if v & !0xffff != 0 {
                    return Err(Fault::GeneralProtection);
                }
                c.mxcsr = v;
            }
            Op::Stmxcsr => {
                let Operand::Mem(m) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                mem::write(ea(c, &m), 4, c.mxcsr as u64);
            }
            Op::Comi(..) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let (src, b) = pass(c, &s)?;
                let t = legacy(
                    c,
                    i.op,
                    i.size,
                    Operand::Xmm(1),
                    c.xmm[dn as usize],
                    src,
                    b,
                    N,
                    [0, 0],
                )?;
                c.flags = t.flags;
            }
            Op::Ptest(k) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = yget(c, dn);
                let b = vget(c, &s, 0)?;
                let f = sse4::ptest(a[..nl].iter().copied(), b[..nl].iter().copied(), k);
                c.flags.set_bits(fl::ARITH, f);
            }
            Op::Pcmpstr(k) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = c.xmm[dn as usize];
                let b = vget(c, &s, 0)?[0];
                sse4::pcmpstr(c, k, i.size, a, b, imm, true);
            }
            Op::Movmsk(dbl) => {
                let v = vget(c, &s, 0)?;
                let mut r = 0u64;
                let (w, top) = if dbl { (8u8, 63) } else { (4, 31) };
                let per = 16 / w as usize;
                for (l, x) in v.iter().enumerate().take(nl) {
                    for k in 0..per {
                        r |= (lane(*x, w, k) >> top & 1) << (l * per + k);
                    }
                }
                set(c, &d, 4, r);
            }
            Op::Pmovmskb => {
                let v = vget(c, &s, 0)?;
                let mut r = 0u64;
                for (l, x) in v.iter().enumerate().take(nl) {
                    for (k, b) in xmm_bytes(*x).iter().enumerate() {
                        r |= ((b >> 7) as u64) << (16 * l + k);
                    }
                }
                set(c, &d, 4, r);
            }
            Op::Pmovx { signed, from, to } => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = vget(c, &s, 0)?[0];
                let r = [
                    sse4::pmovx(b, signed, from, to, 0),
                    sse4::pmovx(b, signed, from, to, 1),
                ];
                put(c, i, dn, r);
            }
            Op::Cmpf(ty) if imm >= 8 => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = yget(c, i.vreg);
                let b = vget(c, &s, 0)?;
                let mut r = [[0u64; 2]; 2];
                for l in 0..nl {
                    r[l] = cmp32(ty, a[l], b[l], imm);
                }
                put(c, i, dn, r);
            }
            // conversions from a 128-bit source to a 256-bit result: lane L converts the
            // source's qword L
            Op::Cvtps2pd | Op::Cvtdq2pd => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = vget(c, &s, 0)?[0];
                let mut r = [[0u64; 2]; 2];
                for (l, rl) in r.iter_mut().enumerate().take(nl) {
                    let t = legacy(
                        c,
                        i.op,
                        16,
                        Operand::Xmm(1),
                        [0, 0],
                        Operand::Xmm(2),
                        [b[l], 0],
                        N,
                        [0, 0],
                    )?;
                    *rl = t.xmm[1];
                }
                put(c, i, dn, r);
            }
            // conversions from 256 bits to a 128-bit result
            Op::Cvtpd2ps | Op::Cvtpd2dq(_) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = vget(c, &s, 0)?;
                let mut r = [0u64; 2];
                for l in 0..nl {
                    let t = legacy(
                        c,
                        i.op,
                        16,
                        Operand::Xmm(1),
                        [0, 0],
                        Operand::Xmm(2),
                        b[l],
                        N,
                        [0, 0],
                    )?;
                    r[l] = t.xmm[1][0];
                }
                put128(c, dn, r);
            }
            Op::Vbcast(e) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = vget(c, &s, 0)?[0];
                let r = if e == 16 {
                    b
                } else {
                    let x = lane(b, e, 0);
                    let mut r = [0u64; 2];
                    for k in 0..16 / e as usize {
                        set_lane(&mut r, e, k, x);
                    }
                    r
                };
                put(c, i, dn, [r, r]);
            }
            Op::Vins128 => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let mut a = yget(c, i.vreg);
                let b = vget(c, &s, 0)?[0];
                a[imm as usize & 1] = b;
                put(c, i, dn, a);
            }
            Op::Vext128 => {
                let Operand::Xmm(sn) = s else {
                    return Err(Fault::InvalidOpcode);
                };
                let v = yget(c, sn)[imm as usize & 1];
                match d {
                    Operand::Xmm(dn) => put128(c, dn, v),
                    Operand::Mem(m) => mem::write128(ea(c, &m), v),
                    _ => return Err(Fault::InvalidOpcode),
                }
            }
            Op::Vperm2 => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = yget(c, i.vreg);
                let b = vget(c, &s, 0)?;
                let src = [a[0], a[1], b[0], b[1]];
                let mut r = [[0u64; 2]; 2];
                for (l, rl) in r.iter_mut().enumerate() {
                    let sel = imm >> (4 * l);
                    *rl = if sel & 8 != 0 {
                        [0, 0]
                    } else {
                        src[sel as usize & 3]
                    };
                }
                put(c, i, dn, r);
            }
            Op::Vpermil(w) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let mut r = [[0u64; 2]; 2];
                if let Operand::Imm(_) = third {
                    let src = vget(c, &s, 0)?;
                    for l in 0..nl {
                        for k in 0..16 / w as usize {
                            let sel = if w == 4 {
                                (imm >> (2 * k)) & 3
                            } else {
                                (imm >> (2 * l + k)) & 1
                            };
                            set_lane(&mut r[l], w, k, lane(src[l], w, sel as usize));
                        }
                    }
                } else {
                    let data = yget(c, i.vreg);
                    let ctl = vget(c, &s, 0)?;
                    for l in 0..nl {
                        for k in 0..16 / w as usize {
                            let x = lane(ctl[l], w, k);
                            let sel = if w == 4 { x & 3 } else { (x >> 1) & 1 };
                            set_lane(&mut r[l], w, k, lane(data[l], w, sel as usize));
                        }
                    }
                }
                put(c, i, dn, r);
            }
            Op::Vperm(w) => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let data = vget(c, &s, 0)?;
                let get = |k: usize| -> u64 {
                    let per = 16 / w as usize;
                    lane(data[k / per], w, k % per)
                };
                let mut r = [[0u64; 2]; 2];
                let per = 16 / w as usize;
                let idx = yget(c, i.vreg);
                for k in 0..2 * per {
                    let sel = if w == 4 {
                        lane(idx[k / per], 4, k % per) as usize & 7
                    } else {
                        (imm as usize >> (2 * k)) & 3
                    };
                    set_lane(&mut r[k / per], w, k % per, get(sel));
                }
                put(c, i, dn, r);
            }
            Op::Vmaskmov(e) => {
                let mask = yget(c, i.vreg);
                let per = 16 / e as usize;
                match (d, s) {
                    (Operand::Xmm(dn), Operand::Mem(m)) => {
                        let a = ea(c, &m);
                        let mut r = [[0u64; 2]; 2];
                        for k in 0..nl * per {
                            if lane(mask[k / per], e, k % per) >> (e * 8 - 1) & 1 != 0 {
                                let v = mem::read(a + (k * e as usize) as u64, e);
                                set_lane(&mut r[k / per], e, k % per, v);
                            }
                        }
                        put(c, i, dn, r);
                    }
                    (Operand::Mem(m), Operand::Xmm(sn)) => {
                        let a = ea(c, &m);
                        let v = yget(c, sn);
                        for k in 0..nl * per {
                            if lane(mask[k / per], e, k % per) >> (e * 8 - 1) & 1 != 0 {
                                mem::write(
                                    a + (k * e as usize) as u64,
                                    e,
                                    lane(v[k / per], e, k % per),
                                );
                            }
                        }
                    }
                    _ => return Err(Fault::InvalidOpcode),
                }
            }
            Op::Vgather { idx, elem } => gather(c, i, idx, elem)?,
            Op::Fma(k, order, ty) => fma(c, i, k, order, ty)?,
            Op::Cvtph2ps => {
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = vget(c, &s, 0)?[0];
                let mut r = [[0u64; 2]; 2];
                for k in 0..4 * nl {
                    let h = lane(b, 2, k) as u16;
                    set_lane(&mut r[k / 4], 4, k % 4, f16_to_f32(h) as u64);
                }
                put(c, i, dn, r);
            }
            Op::Cvtps2ph => {
                let Operand::Xmm(sn) = s else {
                    return Err(Fault::InvalidOpcode);
                };
                let v = yget(c, sn);
                let rc = if imm & 4 != 0 {
                    (c.mxcsr >> 13) as u8 & 3
                } else {
                    imm & 3
                };
                let mut r = [0u64; 2];
                for k in 0..4 * nl {
                    let h = f32_to_f16(daz32(lane(v[k / 4], 4, k % 4) as u32), rc);
                    set_lane(&mut r, 2, k, h as u64);
                }
                match d {
                    Operand::Xmm(dn) => put128(c, dn, r),
                    Operand::Mem(_) if super::unmasked_fault_pending(c) => {}
                    Operand::Mem(m) => {
                        let a = ea(c, &m);
                        if nl == 2 {
                            mem::write128(a, r);
                        } else {
                            mem::write(a, 8, r[0]);
                        }
                    }
                    _ => return Err(Fault::InvalidOpcode),
                }
            }
            Op::Andn
            | Op::Bextr
            | Op::Blsx(_)
            | Op::Bzhi
            | Op::Pdep
            | Op::Pext
            | Op::Mulx
            | Op::Rorx
            | Op::Shx(_) => bmi(c, i)?,
            _ => generic(c, i)?,
        }
    }
    Ok(())
}

const N: Operand = Operand::None;

/// The legacy source operand and value for `s`: vector registers and memory of 16 bytes or
/// more become XMM2 (read here, unaligned); smaller memory, GPRs and immediates pass through.
unsafe fn pass(c: &CpuState, s: &Operand) -> Result<(Operand, [u64; 2]), Fault> {
    Ok(match *s {
        Operand::Xmm(n) => (Operand::Xmm(2), c.xmm[n as usize & 15]),
        // SAFETY: a memory operand of 16 bytes or more: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        Operand::Mem(m) if m.size >= 16 => (Operand::Xmm(2), unsafe { vget(c, s, 0)? }[0]),
        o => (o, [0, 0]),
    })
}

/// VEX forms of legacy lane operations (and the 128-bit forms with a GPR or memory
/// destination), through [`legacy`].
unsafe fn generic(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let [d, s, third] = i.ops;
    let nl = if i.vex == 2 { 2 } else { 1 };
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        let Operand::Xmm(dn) = d else {
            // a GPR or memory destination (VMOVD/Q, VMOVSS/SD/LPS/HPS stores, VPEXTR*,
            // VEXTRACTPS, VCVT*2SI): 128-bit forms only
            let (src, b) = pass(c, &s)?;
            let t = legacy(c, i.op, i.size, d, [0, 0], src, b, third, [0, 0])?;
            c.gpr = t.gpr;
            c.flags = t.flags;
            return Ok(());
        };
        let a = yget(c, i.vreg);
        // the source: whole (both lanes) for vector registers and 16/32-byte memory
        let (src, mut b) = match s {
            Operand::Xmm(n) => (Operand::Xmm(2), yget(c, n)),
            Operand::Mem(m) if m.size >= 16 => (Operand::Xmm(2), vget(c, &s, 0)?),
            o => (o, [[0, 0]; 2]),
        };
        // shifts by a count: the count is the low qword of xmm/m128 for both lanes
        if matches!(i.op, Op::Pi(Pi::ShlV(_) | Pi::ShrV(_) | Pi::SarV(_))) {
            b[1] = b[0];
        }
        let (third, mask) = match third {
            Operand::Xmm(k) => (N, yget(c, k)),
            o => (o, [[0, 0]; 2]),
        };
        let lsize = if i.size == 32 { 16 } else { i.size };
        let mut r = [[0u64; 2]; 2];
        for l in 0..nl {
            // per-lane immediates
            let th = match (i.op, third) {
                (Op::Blend(4), Operand::Imm(v)) => Operand::Imm(v >> (4 * l)),
                (Op::Blend(8) | Op::Shufpd, Operand::Imm(v)) => Operand::Imm(v >> (2 * l)),
                (Op::Mpsadbw, Operand::Imm(v)) => Operand::Imm(v >> (3 * l)),
                (_, o) => o,
            };
            let t = legacy(
                c,
                i.op,
                lsize,
                Operand::Xmm(1),
                a[l],
                src,
                b[l],
                th,
                mask[l],
            )?;
            r[l] = t.xmm[1];
        }
        put(c, i, dn, r);
    }
    Ok(())
}

/// VCMPPS/PD/SS/SD with the AVX predicates 8..31 on one lane (SDM table 3-1): bits 0..3 the
/// relation, bit 4 swaps signalling and quiet.
fn cmp32(ty: FpTy, a: [u64; 2], b: [u64; 2], imm: u8) -> [u64; 2] {
    let p = imm & 15;
    let sig_base = matches!(p, 1 | 2 | 5 | 6 | 9 | 10 | 13 | 14);
    let signal = sig_base ^ (imm & 16 != 0);
    let rel = |lt: bool, eq: bool, gt: bool, un: bool| match p {
        0 => eq,
        1 => lt,
        2 => lt || eq,
        3 => un,
        4 => !eq,
        5 => !lt,
        6 => !(lt || eq),
        7 => !un,
        8 => eq || un,
        9 => lt || un,
        10 => lt || eq || un,
        11 => false,
        12 => lt || gt,
        13 => gt || eq,
        14 => gt,
        _ => true,
    };
    let p4 = |x: u64, y: u64| {
        sse_in32(x as u32, y as u32, signal);
        let (x, y) = (cvt_in32(x as u32), cvt_in32(y as u32));
        let un = x.is_nan() || y.is_nan();
        if rel(x < y, x == y, x > y, un) {
            0xffff_ffff
        } else {
            0
        }
    };
    let p8 = |x: u64, y: u64| {
        sse_in64(x, y, signal);
        let (x, y) = (cvt_in64(x), cvt_in64(y));
        let un = x.is_nan() || y.is_nan();
        if rel(x < y, x == y, x > y, un) {
            u64::MAX
        } else {
            0
        }
    };
    match ty {
        FpTy::Ps => map_lanes(a, b, 4, p4),
        FpTy::Pd => map_lanes(a, b, 8, p8),
        FpTy::Ss => {
            let mut r = a;
            set_lane(&mut r, 4, 0, p4(lane(a, 4, 0), lane(b, 4, 0)));
            r
        }
        FpTy::Sd => [p8(a[0], b[0]), a[1]],
    }
}

/// VGATHER/VPGATHER: element by element, each one's mask cleared as it lands, so a fault
/// leaves a state the instruction restarts from (SDM: the completed elements' mask bits are
/// clear). At the end the whole mask register is zero.
unsafe fn gather(c: &mut CpuState, i: &Inst, idx: u8, elem: u8) -> Result<(), Fault> {
    let (Operand::Xmm(dn), Operand::Mem(m)) = (i.ops[0], i.ops[1]) else {
        return Err(Fault::InvalidOpcode);
    };
    let vl = vlen(i) as usize;
    let n = vl / idx.max(elem) as usize;
    // the destination and mask are 256 bits only when the elements fill them
    let dl = n * elem as usize;
    let mn = i.vreg;
    let index = yget(c, m.index);
    let get_l = |v: Y, w: u8, k: usize| lane(v[k * w as usize / 16], w, k % (16 / w as usize));
    for k in 0..n {
        let mask = yget(c, mn);
        if get_l(mask, elem, k) >> (elem * 8 - 1) & 1 == 0 {
            continue;
        }
        let ix = get_l(index, idx, k);
        let ix = if idx == 4 {
            ix as u32 as i32 as i64 as u64
        } else {
            ix
        };
        let mut a = (m.disp as u64).wrapping_add(ix << m.scale);
        if m.base != NO_REG {
            a = a.wrapping_add(c.gpr[m.base as usize]);
        }
        if m.addr32 {
            a = a as u32 as u64;
        }
        a = match m.seg {
            Seg::None => a,
            Seg::Fs => a.wrapping_add(c.fs_base),
            Seg::Gs => a.wrapping_add(c.gs_base),
        };
        // SAFETY: one gathered element of `elem` bytes: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        let v = unsafe { mem::read(a, elem) };
        let per = 16 / elem as usize;
        let (h, j) = (k / per, k % per);
        let (dr, mr) = (dn as usize & 15, mn as usize & 15);
        if h == 0 {
            set_lane(&mut c.xmm[dr], elem, j, v);
            set_lane(&mut c.xmm[mr], elem, j, 0);
        } else {
            set_lane(&mut c.ymmh[dr], elem, j, v);
            set_lane(&mut c.ymmh[mr], elem, j, 0);
        }
    }
    // the elements past `n` and (for 128-bit results) the upper halves are zeroed
    for r in [dn as usize & 15, mn as usize & 15] {
        let mut v = [c.xmm[r], c.ymmh[r]];
        for k in n..32 / elem as usize {
            let per = 16 / elem as usize;
            set_lane(&mut v[k / per], elem, k % per, 0);
        }
        if dl <= 16 {
            v[1] = [0, 0];
        }
        c.xmm[r] = v[0];
        c.ymmh[r] = v[1];
    }
    let mr = mn as usize & 15;
    c.xmm[mr] = [0, 0];
    c.ymmh[mr] = [0, 0];
    Ok(())
}

// ---- FMA ----

mod hwf {
    #[inline(always)]
    pub fn fmadd_s(a: f32, b: f32, c: f32) -> f32 {
        let r: f32;
        // SAFETY: one FP instruction on registers (d = c + a * b, one rounding).
        unsafe {
            std::arch::asm!("fmadd {r:s}, {a:s}, {b:s}, {c:s}", r = lateout(vreg) r, a = in(vreg) a,
                b = in(vreg) b, c = in(vreg) c, options(nomem, nostack))
        };
        r
    }
    #[inline(always)]
    pub fn fmadd_d(a: f64, b: f64, c: f64) -> f64 {
        let r: f64;
        // SAFETY: as above.
        unsafe {
            std::arch::asm!("fmadd {r:d}, {a:d}, {b:d}, {c:d}", r = lateout(vreg) r, a = in(vreg) a,
                b = in(vreg) b, c = in(vreg) c, options(nomem, nostack))
        };
        r
    }
}

/// One FMA element (`w` 4 or 8 bytes): `±(a * b) ± c` (`neg_p`, `neg_c`), one rounding, with
/// x86's special cases as Rosetta 2 shows them (2026-10-20 probes, x86-emulator.md 10.24):
/// - a NaN operand gives the first NaN of a, b, c (the formula's order, whatever the operand
///   order 132/213/231), quieted, and with its sign flipped when the formula negates that
///   operand (the product's first factor for VFNMADD/VFNMSUB, the addend for VFMSUB/VFNMSUB);
/// - IE for an SNaN operand, and for inf * 0 only when no operand is a NaN (inf * 0 + QNaN is
///   the QNaN, no exception), which then gives the default NaN;
/// - DE for a denormal operand when none is a NaN.
fn fma_elem(w: u8, a: u64, b: u64, cc: u64, neg_p: bool, neg_c: bool) -> u64 {
    let (sign, qbit, expm, fracm, indef) = if w == 4 {
        (
            1u64 << 31,
            1u64 << 22,
            0x7f80_0000u64,
            0x7f_ffffu64,
            F32_INDEF as u64,
        )
    } else {
        (
            1 << 63,
            1 << 51,
            0x7ff0_0000_0000_0000,
            0xf_ffff_ffff_ffff,
            F64_INDEF,
        )
    };
    let nan = |v: u64| v & expm == expm && v & fracm != 0;
    let snan = |v: u64| nan(v) && v & qbit == 0;
    let inf = |v: u64| v & expm == expm && v & fracm == 0;
    let zero = |v: u64| v & !sign == 0;
    let den = |v: u64| v & expm == 0 && v & fracm != 0;
    let a = if neg_p { a ^ sign } else { a };
    let cc = if neg_c { cc ^ sign } else { cc };
    // DAZ: denormal operands are zeros (no DE)
    let (a, b, cc) = if w == 4 {
        (
            daz32(a as u32) as u64,
            daz32(b as u32) as u64,
            daz32(cc as u32) as u64,
        )
    } else {
        (daz64(a), daz64(b), daz64(cc))
    };
    let ops = [a, b, cc];
    if ops.iter().any(|&v| snan(v)) {
        raise_mx(MX_IE);
    }
    if let Some(&v) = ops.iter().find(|&&v| nan(v)) {
        return v | qbit;
    }
    if (inf(a) && zero(b)) || (zero(a) && inf(b)) {
        raise_mx(MX_IE);
        return indef;
    }
    if ops.iter().any(|&v| den(v)) {
        raise_mx(MX_DE);
    }
    let r = if w == 4 {
        let (x, y, z) = (
            f32::from_bits(a as u32),
            f32::from_bits(b as u32),
            f32::from_bits(cc as u32),
        );
        fma32(x, y, z, || hwf::fmadd_s(x, y, z)) as u64
    } else {
        let (x, y, z) = (f64::from_bits(a), f64::from_bits(b), f64::from_bits(cc));
        fma64(x, y, z, || hwf::fmadd_d(x, y, z))
    };
    // an invalid sum (inf - inf): x86's default NaN is negative
    if nan(r) { indef } else { r }
}

unsafe fn fma(c: &mut CpuState, i: &Inst, k: FmaK, order: u8, ty: FpTy) -> Result<(), Fault> {
    let Operand::Xmm(dn) = i.ops[0] else {
        return Err(Fault::InvalidOpcode);
    };
    let x1 = yget(c, dn);
    let x2 = yget(c, i.vreg);
    // SAFETY: a memory source operand: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    let x3 = unsafe { vget(c, &i.ops[1], 0)? };
    let w = if matches!(ty, FpTy::Ps | FpTy::Ss) {
        4
    } else {
        8
    };
    let scalar = matches!(ty, FpTy::Ss | FpTy::Sd);
    let per = 16 / w as usize;
    let nl = if i.vex == 2 && !scalar { 2 } else { 1 };
    let mut r = x1;
    for l in 0..nl {
        for e in 0..if scalar { 1 } else { per } {
            let (v1, v2, v3) = (lane(x1[l], w, e), lane(x2[l], w, e), lane(x3[l], w, e));
            let (a, b, cc) = match order {
                132 => (v1, v3, v2),
                213 => (v2, v1, v3),
                _ => (v2, v3, v1),
            };
            // MADDSUB: even elements subtract; MSUBADD: even elements add
            let even = e % 2 == 0;
            let (neg_p, neg_c) = match k {
                FmaK::Madd => (false, false),
                FmaK::Msub => (false, true),
                FmaK::Nmadd => (true, false),
                FmaK::Nmsub => (true, true),
                FmaK::Maddsub => (false, even),
                FmaK::Msubadd => (false, !even),
            };
            set_lane(&mut r[l], w, e, fma_elem(w, a, b, cc, neg_p, neg_c));
        }
    }
    if scalar {
        put128(c, dn, r[0]);
    } else {
        put(c, i, dn, r);
    }
    Ok(())
}

// ---- F16C ----

/// Half to single precision (exact); an SNaN raises IE and is quieted.
fn f16_to_f32(h: u16) -> u32 {
    let s = ((h & 0x8000) as u32) << 16;
    let e = (h >> 10) & 0x1f;
    let m = (h & 0x3ff) as u32;
    match (e, m) {
        (0, 0) => s,
        (0, _) => {
            // denormal: normalize
            let sh = m.leading_zeros() - 21;
            let m = (m << sh) & 0x3ff;
            s | ((127 - 15 + 1 - sh) << 23) | (m << 13)
        }
        (31, 0) => s | 0x7f80_0000,
        (31, _) => {
            if m & 0x200 == 0 {
                raise_mx(MX_IE);
            }
            s | 0x7fc0_0000 | (m << 13)
        }
        _ => s | ((e as u32 + 127 - 15) << 23) | (m << 13),
    }
}

const MX_OE: u32 = 8;
const MX_UE: u32 = 0x10;

/// Single to half precision rounded by `rc` (0 nearest even, 1 down, 2 up, 3 toward zero),
/// with x86's flags (IE for an SNaN, DE for a denormal operand, OE, UE, PE).
fn f32_to_f16(x: u32, rc: u8) -> u16 {
    let neg = x >> 31 != 0;
    let s = ((x >> 16) & 0x8000) as u16;
    let e = (x >> 23) & 0xff;
    let m = x & 0x7f_ffff;
    if e == 0xff {
        if m == 0 {
            return s | 0x7c00;
        }
        if m & 0x40_0000 == 0 {
            raise_mx(MX_IE);
        }
        return s | 0x7e00 | (m >> 13) as u16;
    }
    if e == 0 && m == 0 {
        return s;
    }
    if e == 0 {
        raise_mx(MX_DE);
    }
    let (sig, exp2) = if e == 0 {
        (m as u64, -149i32)
    } else {
        ((m | 0x80_0000) as u64, e as i32 - 150)
    };
    let top = 63 - sig.leading_zeros() as i32 + exp2;
    let tiny = top < -14;
    let mut q = if tiny { -24 } else { top - 10 };
    let shift = q - exp2;
    let (mut r, rem, half) = if shift <= 0 {
        (sig << (-shift) as u32, 0u64, 1u64)
    } else if shift >= 64 {
        (0, 1, u64::MAX)
    } else {
        (
            sig >> shift,
            sig & ((1u64 << shift) - 1),
            1u64 << (shift - 1),
        )
    };
    let inexact = rem != 0;
    let up = match rc & 3 {
        0 => rem > half || (rem == half && r & 1 == 1),
        1 => inexact && neg,
        2 => inexact && !neg,
        _ => false,
    };
    if up {
        r += 1;
        if r == 2048 {
            r = 1024;
            q += 1;
        }
    }
    if inexact {
        raise_mx(MX_PE);
        if tiny {
            raise_mx(MX_UE);
        }
    }
    if r >= 1024 {
        let ee = q + 25;
        if ee > 30 {
            raise_mx(MX_OE | MX_PE);
            let to_inf = match rc & 3 {
                0 => true,
                1 => neg,
                2 => !neg,
                _ => false,
            };
            return if to_inf { s | 0x7c00 } else { s | 0x7bff };
        }
        s | (ee as u16) << 10 | (r as u16 & 0x3ff)
    } else {
        s | r as u16
    }
}

// ---- BMI1 / BMI2 ----

fn parity(v: u64) -> bool {
    (v as u8).count_ones().is_multiple_of(2)
}

/// Flags of a BMI result: SF/ZF/PF from `res`, CF given, OF and AF clear.
fn bmi_flags(c: &mut CpuState, res: u64, size: u8, cf: bool) {
    let bits = size as u32 * 8;
    let mut f = 0;
    if res == 0 {
        f |= fl::ZF;
    }
    if res >> (bits - 1) & 1 != 0 {
        f |= fl::SF;
    }
    if parity(res) {
        f |= fl::PF;
    }
    if cf {
        f |= fl::CF;
    }
    c.flags.set_bits(fl::ARITH, f);
}

unsafe fn bmi(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let s = i.size;
    let bits = s as u32 * 8;
    let m = size_mask(s as u64);
    let [d, src, third] = i.ops;
    let vr = Operand::Gpr {
        num: i.vreg,
        size: s,
    };
    // SAFETY: a memory source operand: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        let v = get(c, &src, s);
        match i.op {
            Op::Andn => {
                let r = !get(c, &vr, s) & v & m;
                set(c, &d, s, r);
                bmi_flags(c, r, s, false);
            }
            Op::Bextr => {
                let ctl = get(c, &vr, s);
                let start = (ctl & 0xff) as u32;
                let len = ((ctl >> 8) & 0xff) as u32;
                let r = if start >= bits {
                    0
                } else {
                    let x = v >> start;
                    if len >= 64 {
                        x
                    } else {
                        x & ((1u64 << len) - 1)
                    }
                } & m;
                set(c, &d, s, r);
                bmi_flags(c, r, s, false);
            }
            Op::Blsx(k) => {
                let r = match k {
                    1 => v.wrapping_sub(1) & v,
                    2 => v.wrapping_sub(1) ^ v,
                    _ => v.wrapping_neg() & v,
                } & m;
                set(c, &d, s, r);
                // BLSR/BLSMSK: CF when the source is zero; BLSI: CF when it is not
                let cf = if k == 3 { v != 0 } else { v == 0 };
                bmi_flags(c, r, s, cf);
            }
            Op::Bzhi => {
                let n = (get(c, &vr, s) & 0xff) as u32;
                let r = if n < bits { v & ((1u64 << n) - 1) } else { v } & m;
                set(c, &d, s, r);
                bmi_flags(c, r, s, n > bits - 1);
            }
            Op::Pdep | Op::Pext => {
                let a = get(c, &vr, s);
                let mut r = 0u64;
                let mut k = 0;
                for bit in 0..bits {
                    if v >> bit & 1 != 0 {
                        if i.op == Op::Pdep {
                            r |= (a >> k & 1) << bit;
                        } else {
                            r |= (a >> bit & 1) << k;
                        }
                        k += 1;
                    }
                }
                set(c, &d, s, r & m);
            }
            Op::Mulx => {
                let x = c.gpr[reg::RDX] & m;
                let p = x as u128 * v as u128;
                let (lo, hi) = (p as u64 & m, (p >> bits) as u64 & m);
                set(c, &vr, s, lo);
                set(c, &d, s, hi);
            }
            Op::Rorx => {
                let n = if let Operand::Imm(k) = third {
                    k as u32
                } else {
                    0
                } & (bits - 1);
                let r = if n == 0 {
                    v
                } else {
                    ((v >> n) | (v << (bits - n))) & m
                };
                set(c, &d, s, r);
            }
            Op::Shx(k) => {
                let n = (get(c, &vr, s) as u32) & (bits - 1);
                let r = match k {
                    0 => ((sext(v, s as u64) as i64) >> n) as u64,
                    1 => v << n,
                    _ => v >> n,
                } & m;
                set(c, &d, s, r);
            }
            _ => return Err(Fault::InvalidOpcode),
        }
    }
    Ok(())
}
