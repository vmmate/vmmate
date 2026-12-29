//! Legacy-encoded SSE4.1 / SSE4.2 forms (66 0F 38 xx, 66 0F 3A xx), CRC32 (F2 0F 38 F0/F1)
//! and MOVBE (0F 38 F0/F1). The VEX forms are in `vex.rs`.
//!
//! Written from the Intel SDM vol. 2 (the instruction pages and Appendix A's three-byte opcode
//! maps).

use super::*;

/// The SSE4 operation of 66 0F 38 `op2` (None: not an SSE4.1/4.2 opcode of that map).
pub(super) fn op38(op2: u8) -> Option<(Op, u8)> {
    // (operation, memory operand size)
    Some(match op2 {
        0x10 => (Op::Blendv(1), 16),
        0x14 => (Op::Blendv(4), 16),
        0x15 => (Op::Blendv(8), 16),
        0x17 => (Op::Ptest(0), 16),
        0x20..=0x25 | 0x30..=0x35 => {
            let (from, to) = pmovx_widths(op2 & 7);
            (
                Op::Pmovx {
                    signed: op2 < 0x30,
                    from,
                    to,
                },
                16 * from / to,
            )
        }
        0x28 => (Op::P4(P4::MulDq), 16),
        0x29 => (Op::P4(P4::CmpEq64), 16),
        0x2b => (Op::P4(P4::PackUs32), 16),
        0x37 => (Op::P4(P4::CmpGt64), 16),
        0x38 => (Op::P4(P4::MinS(1)), 16),
        0x39 => (Op::P4(P4::MinS(4)), 16),
        0x3a => (Op::P4(P4::MinU(2)), 16),
        0x3b => (Op::P4(P4::MinU(4)), 16),
        0x3c => (Op::P4(P4::MaxS(1)), 16),
        0x3d => (Op::P4(P4::MaxS(4)), 16),
        0x3e => (Op::P4(P4::MaxU(2)), 16),
        0x3f => (Op::P4(P4::MaxU(4)), 16),
        0x40 => (Op::P4(P4::MulLo32), 16),
        0x41 => (Op::Phminposuw, 16),
        _ => return None,
    })
}

/// PMOVSX/ZX widths of opcode low bits 0..5: BW, BD, BQ, WD, WQ, DQ.
pub(super) fn pmovx_widths(k: u8) -> (u8, u8) {
    match k {
        0 => (1, 2),
        1 => (1, 4),
        2 => (1, 8),
        3 => (2, 4),
        4 => (2, 8),
        _ => (4, 8),
    }
}

/// The SSE4 operation of 66 0F 3A `op2` that is an xmm, xmm/m, imm8 form (None otherwise).
pub(super) fn op3a(op2: u8) -> Option<(Op, u8)> {
    Some(match op2 {
        0x08 => (Op::Round(FpTy::Ps), 16),
        0x09 => (Op::Round(FpTy::Pd), 16),
        0x0a => (Op::Round(FpTy::Ss), 4),
        0x0b => (Op::Round(FpTy::Sd), 8),
        0x0c => (Op::Blend(4), 16),
        0x0d => (Op::Blend(8), 16),
        0x0e => (Op::Blend(2), 16),
        0x21 => (Op::Insertps, 4),
        0x40 => (Op::Dp(false), 16),
        0x41 => (Op::Dp(true), 16),
        0x42 => (Op::Mpsadbw, 16),
        _ => return None,
    })
}

/// 66 0F 38 / 66 0F 3A `op2` past the SSSE3 forms (the 66 prefix already taken as mandatory).
pub(super) fn legacy66(d: &mut D, map: u8, op2: u8) -> R<Inst> {
    let m = d.modrm()?;
    if map == 0x38 {
        if op2 == 0x2a {
            // MOVNTDQA xmm, m128 (aligned)
            let rm = d.rm_mem_only(&m, 16)?;
            return Ok(inst(Op::MovX { aligned: true }, 16, [xmm_reg(&m), rm, N]));
        }
        if op2 == 0xf0 || op2 == 0xf1 {
            // MOVBE r16, m16 / m16, r16 (the 66 prefix is the operand size here)
            let s = if d.rex_w() { 8 } else { 2 };
            return movbe(d, &m, op2, s);
        }
        let (o, msz) = op38(op2).ok_or_else(|| unsup(d.b, d.start))?;
        let rm = d.rm_xmm(&m, msz)?;
        return Ok(inst(o, 16, [xmm_reg(&m), rm, N]));
    }
    if let Some((o, msz)) = op3a(op2) {
        let rm = d.rm_xmm(&m, msz)?;
        let imm = d.u8()? as i64;
        return Ok(inst(o, 16, [xmm_reg(&m), rm, Operand::Imm(imm)]));
    }
    Ok(match op2 {
        // PEXTRB/W/D/Q r/m, xmm, imm8 and EXTRACTPS r/m32, xmm, imm8
        0x14..=0x17 => {
            let w = match op2 {
                0x14 => 1,
                0x15 => 2,
                0x16 if d.rex_w() => 8,
                _ => 4,
            };
            // a register destination is a 32/64-bit GPR (zero-extended)
            let rm = if m.md == 3 {
                Operand::Gpr {
                    num: m.rm | d.rex_b(),
                    size: if w == 8 { 8 } else { 4 },
                }
            } else {
                d.rm(&m, w, |_, _| N)?
            };
            let imm = d.u8()? as i64;
            let o = if op2 == 0x17 {
                Op::Extractps
            } else {
                Op::Pextr(w)
            };
            inst(o, w, [rm, xmm_reg(&m), Operand::Imm(imm)])
        }
        // PINSRB xmm, r32/m8, imm8 / PINSRD/Q xmm, r/m32/64, imm8
        0x20 | 0x22 => {
            let w = match op2 {
                0x20 => 1,
                _ if d.rex_w() => 8,
                _ => 4,
            };
            let rm = if m.md == 3 {
                Operand::Gpr {
                    num: m.rm | d.rex_b(),
                    size: if w == 8 { 8 } else { 4 },
                }
            } else {
                d.rm(&m, w, |_, _| N)?
            };
            let imm = d.u8()? as i64;
            inst(Op::Pinsr(w), w, [xmm_reg(&m), rm, Operand::Imm(imm)])
        }
        // PCMPESTRM/ESTRI/ISTRM/ISTRI xmm1, xmm2/m128, imm8
        0x60..=0x63 => {
            let rm = d.rm_xmm(&m, 16)?;
            let imm = d.u8()? as i64;
            let k = match op2 {
                0x60 => 1,
                0x61 => 0,
                0x62 => 3,
                _ => 2,
            };
            // (REX.W: the explicit lengths are RAX/RDX)
            inst(
                Op::Pcmpstr(k),
                if d.rex_w() { 8 } else { 4 },
                [xmm_reg(&m), rm, Operand::Imm(imm)],
            )
        }
        _ => return Err(unsup(d.b, d.start)),
    })
}

/// MOVBE r, m (F0) / m, r (F1) with operand size `s`.
fn movbe(d: &mut D, m: &ModRm, op2: u8, s: u8) -> R<Inst> {
    let r = Operand::Gpr {
        num: m.reg,
        size: s,
    };
    let rm = d.rm_mem_only(m, s)?;
    Ok(if op2 == 0xf0 {
        inst(Op::Movbe, s, [r, rm, N])
    } else {
        inst(Op::Movbe, s, [rm, r, N])
    })
}

/// 0F 38 F0/F1 without a 66 prefix: MOVBE (no prefix) or CRC32 (F2).
pub(super) fn f0f1(d: &mut D, op2: u8) -> R<Inst> {
    let m = d.modrm()?;
    if d.mand == 0xf2 {
        d.rep = 0;
        // CRC32 r32/r64, r/m8 (F0) or r/m16/32/64 (F1; 66: 16 bits)
        let src = if op2 == 0xf0 {
            1
        } else if d.rex_w() {
            8
        } else if d.op16 {
            2
        } else {
            4
        };
        let dst = Operand::Gpr {
            num: m.reg,
            size: if d.rex_w() { 8 } else { 4 },
        };
        let rm = d.rm_gpr(&m, src)?;
        return Ok(inst(Op::Crc32, src, [dst, rm, N]));
    }
    if d.mand != 0 {
        return Err(unsup(d.b, d.start));
    }
    let s = d.osz();
    movbe(d, &m, op2, s)
}
