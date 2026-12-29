//! VEX-encoded instructions (AVX, AVX2, FMA3, F16C, BMI1/BMI2), 64- and 32-bit modes.
//!
//! The 2-byte (C5) and 3-byte (C4) prefixes give REX.R/X/B and W, the extra register vvvv,
//! VEX.L (128 or 256 bits), the implied mandatory prefix (pp) and the opcode map (mmmmm: 0F,
//! 0F 38, 0F 3A). An [`Inst`] keeps them as `vex` (1: 128 bits, 2: 256 bits) and `vreg`; the
//! operands are in the legacy form's order (destination first, the r/m operand second, an
//! immediate or the is4 register third), so a VEX form of a legacy SSE operation is that
//! operation applied in each 128-bit lane with `vreg` standing for the destination's old value
//! ([`Inst::vex`]). VEX forms with a LOCK, 66, F2, F3 or REX prefix are #UD, as are forms
//! that need vvvv = 1111b or a particular L and do not have it.
//!
//! Written from the Intel SDM vol. 2 (2.3 "Intel AVX and VEX", the instruction pages and
//! Appendix A's opcode maps).

use super::*;

struct Vex {
    pp: u8,
    /// VEX.L (256 bits).
    l: bool,
    w: bool,
    vvvv: u8,
    /// All four (inverted) vvvv bits as encoded: in 32-bit mode the top one is not part of the
    /// register number, but forms without a vvvv operand still need 1111b (else #UD).
    vfull: u8,
}

/// An instruction with VEX fields.
fn vx(op: Op, size: u8, ops: [Operand; 3], l: bool, vreg: u8) -> Inst {
    let mut i = inst(op, size, ops);
    i.vex = 1 + l as u8;
    i.vreg = vreg;
    i
}

/// Decode the VEX instruction whose first prefix byte `first` (C4 or C5) was just read.
pub(super) fn decode_vex(d: &mut D, first: u8) -> R<Inst> {
    // LOCK, 66, F2, F3 or REX before VEX: #UD
    if d.lock || d.op16 || d.rep != 0 || d.rex != 0 {
        return Err(unsup(d.b, d.start));
    }
    let b1 = d.u8()?;
    let (mut r, mut x, mut b, map, w, mut vvvv, l, pp);
    if first == 0xc5 {
        r = (!b1 >> 7) & 1;
        x = 0;
        b = 0;
        map = 1;
        w = false;
        vvvv = (!b1 >> 3) & 15;
        l = b1 & 4 != 0;
        pp = b1 & 3;
    } else {
        let b2 = d.u8()?;
        r = (!b1 >> 7) & 1;
        x = (!b1 >> 6) & 1;
        b = (!b1 >> 5) & 1;
        map = b1 & 31;
        w = b2 & 0x80 != 0;
        vvvv = (!b2 >> 3) & 15;
        l = b2 & 4 != 0;
        pp = b2 & 3;
    }
    let vfull = vvvv;
    if d.m32 {
        // 8 registers; the inverted R/X bits are 1 there (that is how VEX is told from
        // LES/LDS), B and vvvv's top bit are ignored
        r = 0;
        x = 0;
        b = 0;
        vvvv &= 7;
    }
    d.rex = 0x40 | (w as u8) << 3 | r << 2 | x << 1 | b;
    d.mand = [0, 0x66, 0xf3, 0xf2][pp as usize];
    d.op16 = false;
    d.rep = 0;
    let v = Vex {
        pp,
        l,
        w,
        vvvv,
        vfull,
    };
    let op = d.u8()?;
    d.start = d.p - 1;
    match map {
        1 => map0f(d, &v, op),
        2 => map38(d, &v, op),
        3 => map3a(d, &v, op),
        _ => Err(unsup(d.b, d.start)),
    }
}

/// #UD unless vvvv is 1111b (no extra register).
fn no_v(d: &D, v: &Vex) -> R<()> {
    if v.vfull != 0 {
        Err(unsup(d.b, d.start))
    } else {
        Ok(())
    }
}

/// #UD unless VEX.L is 0.
fn l0(d: &D, v: &Vex) -> R<()> {
    if v.l {
        Err(unsup(d.b, d.start))
    } else {
        Ok(())
    }
}

/// #UD unless VEX.L is 1.
fn l1(d: &D, v: &Vex) -> R<()> {
    if v.l {
        Ok(())
    } else {
        Err(unsup(d.b, d.start))
    }
}

fn len(v: &Vex) -> u8 {
    if v.l { 32 } else { 16 }
}

/// The 32- or 64-bit GPR size of a form whose VEX.W selects it (32 in 32-bit mode).
fn gsz(d: &D, v: &Vex) -> u8 {
    if v.w && !d.m32 { 8 } else { 4 }
}

/// dest, vvvv, r/m (`msz`-byte memory) binary form.
fn bin(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    let m = d.modrm()?;
    let rm = d.rm_xmm(&m, msz)?;
    Ok(vx(op, len(v), [xmm_reg(&m), rm, N], v.l, v.vvvv))
}

/// dest, vvvv, r/m, imm8.
fn bin_imm(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    let m = d.modrm()?;
    let rm = d.rm_xmm(&m, msz)?;
    let imm = d.u8()? as i64;
    Ok(vx(
        op,
        len(v),
        [xmm_reg(&m), rm, Operand::Imm(imm)],
        v.l,
        v.vvvv,
    ))
}

/// dest, r/m (vvvv must be 1111b).
fn un(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    no_v(d, v)?;
    let m = d.modrm()?;
    let rm = d.rm_xmm(&m, msz)?;
    Ok(vx(op, len(v), [xmm_reg(&m), rm, N], v.l, 0))
}

/// dest, r/m, imm8 (vvvv must be 1111b).
fn un_imm(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    no_v(d, v)?;
    let m = d.modrm()?;
    let rm = d.rm_xmm(&m, msz)?;
    let imm = d.u8()? as i64;
    Ok(vx(op, len(v), [xmm_reg(&m), rm, Operand::Imm(imm)], v.l, 0))
}

/// A scalar form (VEX.L ignored: always 128 bits): dest, vvvv, xmm/m`msz`.
fn scalar(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    let m = d.modrm()?;
    let rm = d.rm_xmm(&m, msz)?;
    Ok(vx(op, 16, [xmm_reg(&m), rm, N], false, v.vvvv))
}

/// A move: load (`load`: reg <- r/m) or store (r/m <- reg), vvvv 1111b.
fn mov(d: &mut D, v: &Vex, op: Op, msz: u8, load: bool, mem_only: bool) -> R<Inst> {
    no_v(d, v)?;
    let m = d.modrm()?;
    if mem_only && m.md == 3 {
        return Err(unsup(d.b, d.start));
    }
    let rm = d.rm_xmm(&m, msz)?;
    let ops = if load {
        [xmm_reg(&m), rm, N]
    } else {
        [rm, xmm_reg(&m), N]
    };
    Ok(vx(op, len(v), ops, v.l, 0))
}

/// A VSIB memory operand (gathers): SIB required, its index is a vector register.
fn vsib(d: &mut D, m: &ModRm, esize: u8) -> R<Mem> {
    if m.md == 3 || m.rm != 4 {
        return Err(unsup(d.b, d.start));
    }
    let sib = d.u8()?;
    let mut mem = Mem {
        base: NO_REG,
        index: (sib >> 3 & 7) | d.rex_x(),
        scale: sib >> 6,
        disp: 0,
        seg: d.seg,
        size: esize,
        addr32: d.addr32,
    };
    let base = sib & 7;
    if base == 5 && m.md == 0 {
        mem.disp = d.i32()?;
    } else {
        mem.base = base | d.rex_b();
    }
    match m.md {
        1 => mem.disp = d.i8()?,
        2 => mem.disp = d.i32()?,
        _ => {}
    }
    Ok(mem)
}

fn fp_ty(pp: u8) -> FpTy {
    match pp {
        1 => FpTy::Pd,
        2 => FpTy::Ss,
        3 => FpTy::Sd,
        _ => FpTy::Ps,
    }
}

fn map0f(d: &mut D, v: &Vex, op: u8) -> R<Inst> {
    let pp = v.pp;
    let n = len(v);
    let ud = |d: &D| Err(unsup(d.b, d.start));
    match (op, pp) {
        // VMOVUPS/UPD
        (0x10, 0 | 1) => mov(d, v, Op::MovX { aligned: false }, n, true, false),
        (0x11, 0 | 1) => mov(d, v, Op::MovX { aligned: false }, n, false, false),
        // VMOVSS/SD: loads and stores (vvvv 1111b), or the three-operand register merge
        (0x10 | 0x11, 2 | 3) => {
            let (o, w) = if pp == 2 {
                (Op::Movss, 4)
            } else {
                (Op::Movsd, 8)
            };
            let m = d.modrm()?;
            if m.md != 3 {
                if v.vfull != 0 {
                    return ud(d);
                }
                let rm = d.rm_xmm(&m, w)?;
                let ops = if op == 0x10 {
                    [xmm_reg(&m), rm, N]
                } else {
                    [rm, xmm_reg(&m), N]
                };
                return Ok(vx(o, w, ops, false, 0));
            }
            let rm = Operand::Xmm(m.rm | d.rex_b());
            let ops = if op == 0x10 {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            Ok(vx(o, w, ops, false, v.vvvv))
        }
        // VMOVLPS/LPD xmm, xmm, m64; VMOVHLPS (register form, no prefix)
        (0x12, 0 | 1) | (0x16, 0 | 1) => {
            l0(d, v)?;
            let hi = op == 0x16;
            let m = d.modrm()?;
            if m.md == 3 {
                if pp != 0 {
                    return ud(d);
                }
                let rm = d.rm_xmm(&m, 16)?;
                let o = if hi { Op::Movlhps } else { Op::Movhlps };
                return Ok(vx(o, 16, [xmm_reg(&m), rm, N], false, v.vvvv));
            }
            let rm = d.rm_xmm(&m, 8)?;
            let o = if hi { Op::MovHi } else { Op::MovLo };
            Ok(vx(o, 8, [xmm_reg(&m), rm, N], false, v.vvvv))
        }
        (0x13 | 0x17, 0 | 1) => {
            l0(d, v)?;
            let o = if op == 0x17 { Op::MovHi } else { Op::MovLo };
            let mut i = mov(d, v, o, 8, false, true)?;
            i.size = 8;
            Ok(i)
        }
        // VMOVSLDUP / VMOVSHDUP / VMOVDDUP
        (0x12, 2) => un(d, v, Op::Vx(Vx::Movsldup), n),
        (0x16, 2) => un(d, v, Op::Vx(Vx::Movshdup), n),
        (0x12, 3) => un(d, v, Op::Vx(Vx::Movddup), if v.l { 32 } else { 8 }),
        (0x14, 0) => bin(d, v, Op::Unpcklps, n),
        (0x14, 1) => bin(d, v, Op::Unpcklpd, n),
        (0x15, 0) => bin(d, v, Op::Unpckhps, n),
        (0x15, 1) => bin(d, v, Op::Unpckhpd, n),
        // VMOVAPS/APD
        (0x28, 0 | 1) => mov(d, v, Op::MovX { aligned: true }, n, true, false),
        (0x29, 0 | 1) => mov(d, v, Op::MovX { aligned: true }, n, false, false),
        // VCVTSI2SS/SD xmm, xmm, r/m32/64
        (0x2a, 2 | 3) => {
            let m = d.modrm()?;
            let isz = gsz(d, v);
            let rm = d.rm_gpr(&m, isz)?;
            Ok(vx(
                Op::Cvtsi2f(pp == 3),
                isz,
                [xmm_reg(&m), rm, N],
                false,
                v.vvvv,
            ))
        }
        // VMOVNTPS/PD m, x/ymm
        (0x2b, 0 | 1) => mov(d, v, Op::MovX { aligned: true }, n, false, true),
        // VCVT(T)SS/SD2SI r, xmm/m
        (0x2c | 0x2d, 2 | 3) => {
            no_v(d, v)?;
            let m = d.modrm()?;
            let isz = gsz(d, v);
            let dbl = pp == 3;
            let rm = d.rm_xmm(&m, if dbl { 8 } else { 4 })?;
            Ok(vx(
                Op::Cvtf2si(dbl, op == 0x2c),
                isz,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: isz,
                    },
                    rm,
                    N,
                ],
                false,
                0,
            ))
        }
        // VUCOMISS/SD, VCOMISS/SD
        (0x2e | 0x2f, 0 | 1) => {
            no_v(d, v)?;
            let m = d.modrm()?;
            let dbl = pp == 1;
            let rm = d.rm_xmm(&m, if dbl { 8 } else { 4 })?;
            Ok(vx(
                Op::Comi(dbl, op == 0x2f),
                0,
                [xmm_reg(&m), rm, N],
                false,
                0,
            ))
        }
        // VMOVMSKPS/PD r32, x/ymm
        (0x50, 0 | 1) => {
            no_v(d, v)?;
            let m = d.modrm()?;
            if m.md != 3 {
                return ud(d);
            }
            let rm = d.rm_xmm(&m, n)?;
            Ok(vx(
                Op::Movmsk(pp == 1),
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    N,
                ],
                v.l,
                0,
            ))
        }
        // VSQRT, VRSQRT, VRCP, arithmetic, min/max
        (0x51..=0x53 | 0x58..=0x5f, _) if op != 0x5a && op != 0x5b => {
            if matches!(op, 0x52 | 0x53) && (pp == 1 || pp == 3) {
                return ud(d);
            }
            let ty = fp_ty(pp);
            let fo = match op {
                0x51 => FpOp::Sqrt,
                0x52 => FpOp::Rsqrt,
                0x53 => FpOp::Rcp,
                0x58 => FpOp::Add,
                0x59 => FpOp::Mul,
                0x5c => FpOp::Sub,
                0x5d => FpOp::Min,
                0x5e => FpOp::Div,
                0x5f => FpOp::Max,
                _ => return ud(d),
            };
            let o = Op::Fp(fo, ty);
            match ty {
                FpTy::Ss => scalar(d, v, o, 4),
                FpTy::Sd => scalar(d, v, o, 8),
                _ if matches!(fo, FpOp::Sqrt | FpOp::Rsqrt | FpOp::Rcp) => un(d, v, o, n),
                _ => bin(d, v, o, n),
            }
        }
        (0x54..=0x57, 0 | 1) => {
            let p = [Pi::And, Pi::AndN, Pi::Or, Pi::Xor][op as usize - 0x54];
            bin(d, v, Op::Pi(p), n)
        }
        // VCVTPS2PD x/ymm, xmm/m64/m128
        (0x5a, 0) => un(d, v, Op::Cvtps2pd, n / 2),
        // VCVTPD2PS xmm, x/ymm/m
        (0x5a, 1) => un(d, v, Op::Cvtpd2ps, n),
        (0x5a, 2) => scalar(d, v, Op::Cvtss2sd, 4),
        (0x5a, 3) => scalar(d, v, Op::Cvtsd2ss, 8),
        (0x5b, 0) => un(d, v, Op::Cvtdq2ps, n),
        (0x5b, 1) => un(d, v, Op::Cvtps2dq(false), n),
        (0x5b, 2) => un(d, v, Op::Cvtps2dq(true), n),
        // packed integer (66)
        (0x60..=0x6d | 0x74..=0x76 | 0xd1..=0xd5 | 0xd8..=0xe5 | 0xe8..=0xef | 0xf1..=0xf6, 1)
        | (0xf8..=0xfe, 1)
            if !matches!(op, 0xd6 | 0xd7 | 0xe6 | 0xe7) =>
        {
            let p = pi_of(op);
            // shifts by a count take xmm/m128 whatever VEX.L is
            let msz = if matches!(p, Pi::ShlV(_) | Pi::ShrV(_) | Pi::SarV(_)) {
                16
            } else {
                n
            };
            bin(d, v, Op::Pi(p), msz)
        }
        // VMOVD/VMOVQ xmm, r/m32/64 and back
        (0x6e | 0x7e, 1) => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            let isz = gsz(d, v);
            let rm = d.rm_gpr(&m, isz)?;
            let ops = if op == 0x6e {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            Ok(vx(Op::MovdQ, isz, ops, false, 0))
        }
        // VMOVDQA / VMOVDQU
        (0x6f, 1 | 2) => mov(d, v, Op::MovX { aligned: pp == 1 }, n, true, false),
        (0x7f, 1 | 2) => mov(d, v, Op::MovX { aligned: pp == 1 }, n, false, false),
        // VPSHUFD / VPSHUFHW / VPSHUFLW
        (0x70, 1..=3) => {
            let o = match pp {
                1 => Op::Pshufd,
                2 => Op::Pshufhw,
                _ => Op::Pshuflw,
            };
            un_imm(d, v, o, n)
        }
        // shifts by an immediate: the destination is vvvv, the source the r/m register
        (0x71..=0x73, 1) => {
            let m = d.modrm()?;
            if m.md != 3 {
                return ud(d);
            }
            let lane = 2u8 << (op - 0x71);
            let kind = match (op, m.reg & 7) {
                (_, 2) => 0,
                (0x71 | 0x72, 4) => 1,
                (_, 6) => 2,
                (0x73, 3) => 3,
                (0x73, 7) => 4,
                _ => return ud(d),
            };
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::PshiftImm(kind, lane),
                n,
                [Operand::Xmm(v.vvvv), Operand::Imm(imm), N],
                v.l,
                m.rm | d.rex_b(),
            ))
        }
        // VZEROUPPER / VZEROALL
        // VZEROUPPER / VZEROALL: vvvv 1111b
        (0x77, 0) => {
            no_v(d, v)?;
            Ok(vx(Op::Vzero(v.l), 0, [N; 3], v.l, 0))
        }
        (0x7c, 1) => bin(d, v, Op::Vx(Vx::HaddPd), n),
        (0x7c, 3) => bin(d, v, Op::Vx(Vx::HaddPs), n),
        (0x7d, 1) => bin(d, v, Op::Vx(Vx::HsubPd), n),
        (0x7d, 3) => bin(d, v, Op::Vx(Vx::HsubPs), n),
        // VMOVQ xmm, xmm/m64
        (0x7e, 2) => {
            l0(d, v)?;
            mov(d, v, Op::MovqX, 8, true, false).map(|mut i| {
                i.size = 8;
                i
            })
        }
        // VLDMXCSR / VSTMXCSR
        (0xae, 0) => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            let o = match m.reg & 7 {
                2 => Op::Ldmxcsr,
                3 => Op::Stmxcsr,
                _ => return ud(d),
            };
            let rm = d.rm_mem_only(&m, 4)?;
            Ok(vx(o, 4, [rm, N, N], false, 0))
        }
        // VCMPPS/PD/SS/SD with predicates 0..31
        (0xc2, _) => {
            let ty = fp_ty(pp);
            let m = d.modrm()?;
            let (msz, l, sz) = match ty {
                FpTy::Ss => (4, false, 16),
                FpTy::Sd => (8, false, 16),
                _ => (n, v.l, n),
            };
            let rm = d.rm_xmm(&m, msz)?;
            // (only imm8[4:0] counts)
            let imm = d.u8()? & 31;
            Ok(vx(
                Op::Cmpf(ty),
                sz,
                [xmm_reg(&m), rm, Operand::Imm(imm as i64)],
                l,
                v.vvvv,
            ))
        }
        // VPINSRW xmm, xmm, r32/m16, imm8
        (0xc4, 1) => {
            l0(d, v)?;
            let m = d.modrm()?;
            let src = if m.md == 3 {
                Operand::Gpr {
                    num: m.rm | d.rex_b(),
                    size: 4,
                }
            } else {
                d.rm_gpr(&m, 2)?
            };
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Pinsrw,
                2,
                [xmm_reg(&m), src, Operand::Imm(imm)],
                false,
                v.vvvv,
            ))
        }
        // VPEXTRW r32, xmm, imm8
        (0xc5, 1) => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            if m.md != 3 {
                return ud(d);
            }
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Pextrw,
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    Operand::Imm(imm),
                ],
                false,
                0,
            ))
        }
        (0xc6, 0) => bin_imm(d, v, Op::Shufps, n),
        (0xc6, 1) => bin_imm(d, v, Op::Shufpd, n),
        (0xd0, 1) => bin(d, v, Op::Vx(Vx::AddsubPd), n),
        (0xd0, 3) => bin(d, v, Op::Vx(Vx::AddsubPs), n),
        // VMOVQ xmm/m64, xmm
        (0xd6, 1) => {
            l0(d, v)?;
            mov(d, v, Op::MovqX, 8, false, false).map(|mut i| {
                i.size = 8;
                i
            })
        }
        // VPMOVMSKB r32, x/ymm
        (0xd7, 1) => {
            no_v(d, v)?;
            let m = d.modrm()?;
            if m.md != 3 {
                return ud(d);
            }
            let rm = d.rm_xmm(&m, n)?;
            Ok(vx(
                Op::Pmovmskb,
                4,
                [
                    Operand::Gpr {
                        num: m.reg,
                        size: 4,
                    },
                    rm,
                    N,
                ],
                v.l,
                0,
            ))
        }
        // VCVTTPD2DQ / VCVTPD2DQ xmm, x/ymm/m; VCVTDQ2PD x/ymm, xmm/m64/m128
        (0xe6, 1) => un(d, v, Op::Cvtpd2dq(true), n),
        (0xe6, 3) => un(d, v, Op::Cvtpd2dq(false), n),
        (0xe6, 2) => un(d, v, Op::Cvtdq2pd, n / 2),
        // VMOVNTDQ m, x/ymm
        (0xe7, 1) => mov(d, v, Op::MovX { aligned: true }, n, false, true),
        // VLDDQU x/ymm, m
        (0xf0, 3) => mov(d, v, Op::Vx(Vx::Lddqu), n, true, true),
        // VMASKMOVDQU xmm1, xmm2 (VEX.128 only, vvvv 1111b, register operands; compilers emit it
        // when AVX is allowed): the legacy instruction, which it is in effect: it writes no
        // register, so no upper half is zeroed, and it stores the selected bytes of xmm1's low
        // 128 bits to DS:rDI. Decoded as the legacy form (vex = 0) so the interpreter, the JIT
        // and the inline path (`VMMATE_X86_MASKMOV`) run it unchanged.
        (0xf7, 1) => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            if m.md != 3 {
                return ud(d);
            }
            let rm = d.rm_xmm(&m, 16)?;
            let mem = Operand::Mem(Mem {
                base: 7,
                index: NO_REG,
                scale: 0,
                disp: 0,
                seg: d.seg,
                size: 16,
                addr32: d.addr32,
            });
            Ok(inst(Op::Maskmovdqu, 16, [xmm_reg(&m), rm, mem]))
        }
        _ => ud(d),
    }
}

fn map38(d: &mut D, v: &Vex, op: u8) -> R<Inst> {
    let n = len(v);
    let ud = |d: &D| Err(unsup(d.b, d.start));
    // BMI1/BMI2 (general-purpose registers; VEX.L must be 0)
    if (0xf2..=0xf7).contains(&op) {
        return bmi38(d, v, op);
    }
    if v.pp != 1 {
        return ud(d);
    }
    let w = v.w;
    match op {
        0x00..=0x0b | 0x1c..=0x1e => {
            let x = match op {
                0x00 => Vx::Pshufb,
                0x01 => Vx::Phaddw,
                0x02 => Vx::Phaddd,
                0x03 => Vx::Phaddsw,
                0x04 => Vx::Pmaddubsw,
                0x05 => Vx::Phsubw,
                0x06 => Vx::Phsubd,
                0x07 => Vx::Phsubsw,
                0x08 => Vx::Psignb,
                0x09 => Vx::Psignw,
                0x0a => Vx::Psignd,
                0x0b => Vx::Pmulhrsw,
                0x1c => Vx::Pabsb,
                0x1d => Vx::Pabsw,
                _ => Vx::Pabsd,
            };
            if op >= 0x1c {
                un(d, v, Op::Vx(x), n)
            } else {
                bin(d, v, Op::Vx(x), n)
            }
        }
        // VAESENC/VAESENCLAST/VAESDEC/VAESDECLAST: VEX.128 (AES + AVX), VEX.256 (VAES, per
        // lane); VAESIMC VEX.128 only, no vvvv
        0xdc..=0xdf => {
            let x = match op {
                0xdc => Vx::Aesenc,
                0xdd => Vx::Aesenclast,
                0xde => Vx::Aesdec,
                _ => Vx::Aesdeclast,
            };
            bin(d, v, Op::Vx(x), n)
        }
        0xdb => {
            l0(d, v)?;
            un(d, v, Op::Vx(Vx::Aesimc), 16)
        }
        // VPERMILPS/PD by vector, VTESTPS/PD
        0x0c | 0x0d if !w => bin(d, v, Op::Vpermil(if op == 0x0c { 4 } else { 8 }), n),
        0x0e | 0x0f if !w => un(d, v, Op::Ptest(if op == 0x0e { 4 } else { 8 }), n),
        // VCVTPH2PS x/ymm, xmm/m64/m128
        0x13 if !w => un(d, v, Op::Cvtph2ps, n / 2),
        // VPERMPS ymm, ymm(indices), ymm/m256
        0x16 if !w => {
            l1(d, v)?;
            bin(d, v, Op::Vperm(4), 32)
        }
        0x17 => un(d, v, Op::Ptest(0), n),
        // VBROADCASTSS (m32; xmm with AVX2), VBROADCASTSD (256 only), VBROADCASTF128 (m128)
        0x18 if !w => un(d, v, Op::Vbcast(4), 4),
        0x19 if !w => {
            l1(d, v)?;
            un(d, v, Op::Vbcast(8), 8)
        }
        0x1a if !w => {
            l1(d, v)?;
            mov(d, v, Op::Vbcast(16), 16, true, true)
        }
        0x20..=0x25 | 0x30..=0x35 => {
            let (from, to) = sse4::pmovx_widths(op & 7);
            un(
                d,
                v,
                Op::Pmovx {
                    signed: op < 0x30,
                    from,
                    to,
                },
                n * from / to,
            )
        }
        // VMOVNTDQA x/ymm, m
        0x2a => mov(d, v, Op::MovX { aligned: true }, n, true, true),
        // VMASKMOVPS/PD load (2C/2D) and store (2E/2F)
        0x2c..=0x2f if !w => {
            let m = d.modrm()?;
            if m.md == 3 {
                return ud(d);
            }
            let e = if op & 1 == 0 { 4 } else { 8 };
            let rm = d.rm_xmm(&m, n)?;
            let ops = if op < 0x2e {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            Ok(vx(Op::Vmaskmov(e), n, ops, v.l, v.vvvv))
        }
        // VPERMD ymm, ymm(indices), ymm/m256
        0x36 if !w => {
            l1(d, v)?;
            bin(d, v, Op::Vperm(4), 32)
        }
        0x41 => {
            l0(d, v)?;
            un(d, v, Op::Phminposuw, 16)
        }
        // VPSRLVD/Q, VPSRAVD, VPSLLVD/Q
        0x45 => bin(d, v, Op::P4(P4::ShrE(if w { 8 } else { 4 })), n),
        0x46 if !w => bin(d, v, Op::P4(P4::SarE(4)), n),
        0x47 => bin(d, v, Op::P4(P4::ShlE(if w { 8 } else { 4 })), n),
        0x28 | 0x29 | 0x2b | 0x37..=0x40 => {
            let (o, _) = sse4::op38(op).ok_or_else(|| unsup(d.b, d.start))?;
            bin(d, v, o, n)
        }
        // VPBROADCASTD/Q/B/W (xmm or memory), VBROADCASTI128 (m128)
        0x58 if !w => un(d, v, Op::Vbcast(4), 4),
        0x59 if !w => un(d, v, Op::Vbcast(8), 8),
        0x78 if !w => un(d, v, Op::Vbcast(1), 1),
        0x79 if !w => un(d, v, Op::Vbcast(2), 2),
        0x5a if !w => {
            l1(d, v)?;
            mov(d, v, Op::Vbcast(16), 16, true, true)
        }
        // VPMASKMOVD/Q load (8C) and store (8E)
        0x8c | 0x8e => {
            let m = d.modrm()?;
            if m.md == 3 {
                return ud(d);
            }
            let e = if w { 8 } else { 4 };
            let rm = d.rm_xmm(&m, n)?;
            let ops = if op == 0x8c {
                [xmm_reg(&m), rm, N]
            } else {
                [rm, xmm_reg(&m), N]
            };
            Ok(vx(Op::Vmaskmov(e), n, ops, v.l, v.vvvv))
        }
        // gathers: 90 VPGATHERDD/DQ, 91 VPGATHERQD/QQ, 92 VGATHERDPS/DPD, 93 VGATHERQPS/QPD
        0x90..=0x93 => {
            let m = d.modrm()?;
            let idx = if op & 1 == 0 { 4 } else { 8 };
            let elem = if w { 8 } else { 4 };
            let mem = vsib(d, &m, elem)?;
            // the destination, index and mask registers must all differ (#UD)
            if m.reg == mem.index || m.reg == v.vvvv || mem.index == v.vvvv {
                return ud(d);
            }
            Ok(vx(
                Op::Vgather { idx, elem },
                n,
                [xmm_reg(&m), Operand::Mem(mem), N],
                v.l,
                v.vvvv,
            ))
        }
        // FMA3
        0x96..=0x9f | 0xa6..=0xaf | 0xb6..=0xbf => {
            let order = match op >> 4 {
                9 => 132,
                0xa => 213,
                _ => 231,
            };
            let lo = op & 15;
            let k = match lo {
                6 => FmaK::Maddsub,
                7 => FmaK::Msubadd,
                8 | 9 => FmaK::Madd,
                0xa | 0xb => FmaK::Msub,
                0xc | 0xd => FmaK::Nmadd,
                _ => FmaK::Nmsub,
            };
            let scalar = lo >= 8 && lo & 1 == 1;
            let ty = match (scalar, w) {
                (false, false) => FpTy::Ps,
                (false, true) => FpTy::Pd,
                (true, false) => FpTy::Ss,
                (true, true) => FpTy::Sd,
            };
            match ty {
                FpTy::Ss => scalar_fma(d, v, Op::Fma(k, order, ty), 4),
                FpTy::Sd => scalar_fma(d, v, Op::Fma(k, order, ty), 8),
                _ => bin(d, v, Op::Fma(k, order, ty), n),
            }
        }
        _ => ud(d),
    }
}

fn scalar_fma(d: &mut D, v: &Vex, op: Op, msz: u8) -> R<Inst> {
    scalar(d, v, op, msz)
}

/// BMI1/BMI2 in map 0F 38 (F2..F7).
fn bmi38(d: &mut D, v: &Vex, op: u8) -> R<Inst> {
    l0(d, v)?;
    let s = gsz(d, v);
    let m = d.modrm()?;
    let r = Operand::Gpr {
        num: m.reg,
        size: s,
    };
    let rm = d.rm_gpr(&m, s)?;
    let vreg = v.vvvv;
    let i = match (op, v.pp) {
        (0xf2, 0) => Op::Andn,
        (0xf3, 0) => {
            let k = m.reg & 7;
            if !(1..=3).contains(&k) {
                return Err(unsup(d.b, d.start));
            }
            // the destination is vvvv
            return Ok(vx(
                Op::Blsx(k),
                s,
                [Operand::Gpr { num: vreg, size: s }, rm, N],
                false,
                0,
            ));
        }
        (0xf5, 0) => Op::Bzhi,
        (0xf5, 2) => Op::Pext,
        (0xf5, 3) => Op::Pdep,
        (0xf6, 3) => Op::Mulx,
        (0xf7, 0) => Op::Bextr,
        (0xf7, 1) => Op::Shx(1),
        (0xf7, 2) => Op::Shx(0),
        (0xf7, 3) => Op::Shx(2),
        _ => return Err(unsup(d.b, d.start)),
    };
    Ok(vx(i, s, [r, rm, N], false, vreg))
}

fn map3a(d: &mut D, v: &Vex, op: u8) -> R<Inst> {
    let n = len(v);
    let ud = |d: &D| Err(unsup(d.b, d.start));
    // RORX r, r/m, imm8 (F2)
    if op == 0xf0 && v.pp == 3 {
        l0(d, v)?;
        no_v(d, v)?;
        let s = gsz(d, v);
        let m = d.modrm()?;
        let rm = d.rm_gpr(&m, s)?;
        let imm = d.u8()? as i64;
        return Ok(vx(
            Op::Rorx,
            s,
            [
                Operand::Gpr {
                    num: m.reg,
                    size: s,
                },
                rm,
                Operand::Imm(imm),
            ],
            false,
            0,
        ));
    }
    if v.pp != 1 {
        return ud(d);
    }
    let w = v.w;
    match op {
        // VPERMQ / VPERMPD ymm, ymm/m256, imm8
        0x00 | 0x01 if w => {
            l1(d, v)?;
            un_imm(d, v, Op::Vperm(8), 32)
        }
        // VPBLENDD
        0x02 if !w => bin_imm(d, v, Op::Blend(4), n),
        // VPERMILPS/PD by immediate
        0x04 | 0x05 if !w => un_imm(d, v, Op::Vpermil(if op == 0x04 { 4 } else { 8 }), n),
        // VPERM2F128 / VPERM2I128
        0x06 | 0x46 if !w => {
            l1(d, v)?;
            bin_imm(d, v, Op::Vperm2, 32)
        }
        0x08 | 0x09 => un_imm(d, v, Op::Round(fp_ty(op & 1)), n),
        0x0a | 0x0b => {
            let ty = if op == 0x0a { FpTy::Ss } else { FpTy::Sd };
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, if op == 0x0a { 4 } else { 8 })?;
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Round(ty),
                16,
                [xmm_reg(&m), rm, Operand::Imm(imm)],
                false,
                v.vvvv,
            ))
        }
        0x0c => bin_imm(d, v, Op::Blend(4), n),
        0x0d => bin_imm(d, v, Op::Blend(8), n),
        0x0e => bin_imm(d, v, Op::Blend(2), n),
        0x0f => bin_imm(d, v, Op::Vx(Vx::Palignr), n),
        // VPCLMULQDQ: VEX.128 (PCLMULQDQ + AVX) and VEX.256 (the VPCLMULQDQ extension), per lane
        0x44 => bin_imm(d, v, Op::Vx(Vx::Pclmulqdq), n),
        // VAESKEYGENASSIST xmm, xmm/m128, imm8 (VEX.128, no vvvv)
        0xdf => {
            l0(d, v)?;
            un_imm(d, v, Op::Vx(Vx::Aeskeygenassist), 16)
        }
        // VPEXTRB/W/D/Q, VEXTRACTPS
        0x14..=0x17 => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            let wd = match op {
                0x14 => 1,
                0x15 => 2,
                0x16 if w && !d.m32 => 8,
                _ => 4,
            };
            let rm = if m.md == 3 {
                Operand::Gpr {
                    num: m.rm | d.rex_b(),
                    size: if wd == 8 { 8 } else { 4 },
                }
            } else {
                d.rm(&m, wd, |_, _| N)?
            };
            let imm = d.u8()? as i64;
            let o = if op == 0x17 {
                Op::Extractps
            } else {
                Op::Pextr(wd)
            };
            Ok(vx(o, wd, [rm, xmm_reg(&m), Operand::Imm(imm)], false, 0))
        }
        // VINSERTF128 / VINSERTI128 ymm, ymm, xmm/m128, imm8
        0x18 | 0x38 if !w => {
            l1(d, v)?;
            bin_imm(d, v, Op::Vins128, 16)
        }
        // VEXTRACTF128 / VEXTRACTI128 xmm/m128, ymm, imm8
        0x19 | 0x39 if !w => {
            l1(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Vext128,
                16,
                [rm, xmm_reg(&m), Operand::Imm(imm)],
                true,
                0,
            ))
        }
        // VCVTPS2PH xmm/m64/m128, x/ymm, imm8
        0x1d if !w => {
            no_v(d, v)?;
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, n / 2)?;
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Cvtps2ph,
                n,
                [rm, xmm_reg(&m), Operand::Imm(imm)],
                v.l,
                0,
            ))
        }
        // VPINSRB xmm, xmm, r32/m8 / VPINSRD/Q xmm, xmm, r/m32/64, imm8
        0x20 | 0x22 => {
            l0(d, v)?;
            let m = d.modrm()?;
            let wd = match op {
                0x20 => 1,
                _ if w && !d.m32 => 8,
                _ => 4,
            };
            let rm = if m.md == 3 {
                Operand::Gpr {
                    num: m.rm | d.rex_b(),
                    size: if wd == 8 { 8 } else { 4 },
                }
            } else {
                d.rm(&m, wd, |_, _| N)?
            };
            let imm = d.u8()? as i64;
            Ok(vx(
                Op::Pinsr(wd),
                wd,
                [xmm_reg(&m), rm, Operand::Imm(imm)],
                false,
                v.vvvv,
            ))
        }
        0x21 => {
            l0(d, v)?;
            let mut i = bin_imm(d, v, Op::Insertps, 4)?;
            i.size = 16;
            Ok(i)
        }
        0x40 => bin_imm(d, v, Op::Dp(false), n),
        0x41 => {
            l0(d, v)?;
            bin_imm(d, v, Op::Dp(true), 16)
        }
        0x42 => bin_imm(d, v, Op::Mpsadbw, n),
        // VBLENDVPS/PD, VPBLENDVB: the mask register in imm8[7:4]
        0x4a..=0x4c if !w => {
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, n)?;
            let is4 = d.u8()?;
            let mask = if d.m32 { (is4 >> 4) & 7 } else { is4 >> 4 };
            let e = match op {
                0x4a => 4,
                0x4b => 8,
                _ => 1,
            };
            Ok(vx(
                Op::Blendv(e),
                n,
                [xmm_reg(&m), rm, Operand::Xmm(mask)],
                v.l,
                v.vvvv,
            ))
        }
        // VPCMPESTRM/ESTRI/ISTRM/ISTRI
        0x60..=0x63 => {
            l0(d, v)?;
            no_v(d, v)?;
            let m = d.modrm()?;
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            let k = match op {
                0x60 => 1,
                0x61 => 0,
                0x62 => 3,
                _ => 2,
            };
            Ok(vx(
                Op::Pcmpstr(k),
                if w && !d.m32 { 8 } else { 4 },
                [xmm_reg(&m), rm, Operand::Imm(imm)],
                false,
                0,
            ))
        }
        _ => ud(d),
    }
}
