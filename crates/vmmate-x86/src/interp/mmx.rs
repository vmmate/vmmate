//! MMX in the interpreter (Intel SDM vol. 1 ch. 9, vol. 2 per instruction).
//!
//! MM0..MM7 alias the x87 physical registers R0..R7 ([`crate::x87`]'s "MMX aliasing"). Every
//! MMX instruction but EMMS first enters MMX state (TOP = 0, all tags valid), even when it then
//! faults; CVTPI2PS/CVTPI2PD with a memory source touch no x87 state (SDM: "the x87 FPU state
//! is unaffected" for the m64 forms). Writes set the register's sign and exponent to all ones.
//! The packed operations reuse the SSE2/SSSE3 code on 128-bit values arranged so that the
//! low 64 bits are the MMX result.

use super::*;
use crate::decode::CvtPi;
use crate::x87;

/// Whether `i` is an MMX instruction (executed by [`exec`]).
pub fn is_mmx(i: &Inst) -> bool {
    matches!(i.op, Op::Emms | Op::Pshufw | Op::Maskmovq | Op::Cvtpi(_))
        || i.ops.iter().any(|o| matches!(o, Operand::Mmx(_)))
}

/// Whether `i` changes the x87 state (MMX state entry; EMMS empties the tags).
pub fn enters_mmx_state(i: &Inst) -> bool {
    match i.op {
        Op::Cvtpi(CvtPi::Pi2Ps | CvtPi::Pi2Pd) => matches!(i.ops[1], Operand::Mmx(_)),
        _ => true,
    }
}

/// A 64-bit source: MMn, memory (`m.size` bytes, zero-extended), the low half of an xmm or a
/// GPR/immediate.
unsafe fn get64(c: &CpuState, o: &Operand, size: u8) -> u64 {
    match *o {
        Operand::Mmx(n) => x87::mmx_get(c, n),
        Operand::Xmm(n) => c.xmm[n as usize][0],
        // SAFETY: `m.size` bytes of guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        Operand::Mem(ref m) => unsafe { mem::read(ea(c, m), m.size) },
        // SAFETY: the same contract as this fn
        _ => unsafe { get(c, o, size) },
    }
}

/// The packed-integer operation `p` on MMX values: the SSE2 code on 128-bit values whose low
/// half is the MMX result.
fn pi64(p: Pi, a: u64, b: u64) -> u64 {
    match p {
        // interleave the high halves: the low-half interleave of the high halves
        Pi::UnpackHi(w) => packed_int(Pi::UnpackLo(w), [a >> 32, 0], [b >> 32, 0])[0],
        // the destination's lanes then the source's: a 128-bit destination [a, b]
        Pi::PackSs(_) | Pi::PackUs16 => packed_int(p, [a, b], [0, 0])[0],
        _ => packed_int(p, [a, 0], [b, 0])[0],
    }
}

/// The SSSE3 operation `v` on MMX values.
fn vx64(v: decode::Vx, a: u64, b: u64, n: u8) -> u64 {
    use decode::Vx;
    match v {
        Vx::Pshufb => {
            let (x, y) = (a.to_le_bytes(), b.to_le_bytes());
            let mut o = [0u8; 8];
            for k in 0..8 {
                o[k] = if y[k] & 0x80 != 0 {
                    0
                } else {
                    x[(y[k] & 7) as usize]
                };
            }
            u64::from_le_bytes(o)
        }
        // pairs of the destination's lanes, then the source's: a 128-bit destination [a, b]
        Vx::Phaddw | Vx::Phaddd | Vx::Phaddsw | Vx::Phsubw | Vx::Phsubd | Vx::Phsubsw => {
            vx_compute(v, [a, b], [0, 0], 0)[0]
        }
        // (dest:src) >> 8*n bytes, 16-byte concatenation
        Vx::Palignr => {
            let cat = (a as u128) << 64 | b as u128;
            if n >= 16 {
                0
            } else {
                (cat >> (8 * n as u32)) as u64
            }
        }
        _ => vx_compute(v, [a, 0], [b, 0], 0)[0],
    }
}

/// Execute MMX instruction `i` (see [`is_mmx`]).
///
/// # Safety
/// As [`super::exec`]: memory operands are host addresses the caller vouches for.
pub unsafe fn exec(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let [d, src, third] = i.ops;
    let imm = if let Operand::Imm(v) = third {
        v as u8
    } else {
        0
    };
    if i.op == Op::Emms {
        x87::emms(c);
        return Ok(());
    }
    if enters_mmx_state(i) {
        x87::mmx_enter(c);
    }
    let Operand::Mmx(dn) = d else {
        // SAFETY: the same contract as this fn
        return unsafe { exec_other_dst(c, i) };
    };
    let a = x87::mmx_get(c, dn);
    // SAFETY: operand reads go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    let r = unsafe {
        match i.op {
            Op::Pi(p) => pi64(p, a, get64(c, &src, 8)),
            Op::Vx(v) => vx64(v, a, get64(c, &src, 8), imm),
            Op::MovdQ => get64(c, &src, i.size),
            Op::MovqX => get64(c, &src, 8),
            Op::Pshufw => {
                let b = get64(c, &src, 8);
                (0..4).fold(0, |r, k| {
                    let s = (imm >> (2 * k)) & 3;
                    r | ((b >> (16 * s)) & 0xffff) << (16 * k)
                })
            }
            Op::PshiftImm(kind, w) => {
                let Operand::Imm(n) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                shift_lanes([a, 0], w, n as u64 & 0xff, kind)[0]
            }
            Op::Pinsrw => {
                let v = get(c, &src, 2) & 0xffff;
                let sh = (imm & 3) as u32 * 16;
                (a & !(0xffff << sh)) | v << sh
            }
            Op::Cvtpi(CvtPi::Ps2Pi(trunc)) => {
                let b = get64(c, &src, 8);
                let mode = cvt_mode(c, trunc);
                let lo = f_to_int(cvt_in32(b as u32), 4, mode);
                let hi = f_to_int(cvt_in32((b >> 32) as u32), 4, mode);
                lo | hi << 32
            }
            Op::Cvtpi(CvtPi::Pd2Pi(trunc)) => {
                // xmm/m128 (aligned, as every legacy-SSE 128-bit memory operand)
                let b = xget(c, &src)?;
                let mode = cvt_mode(c, trunc);
                let lo = f_to_int(cvt_in64(b[0]), 4, mode);
                let hi = f_to_int(cvt_in64(b[1]), 4, mode);
                lo | hi << 32
            }
            Op::Maskmovq => {
                let Operand::Mmx(sn) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                let Operand::Mem(m) = third else {
                    return Err(Fault::InvalidOpcode);
                };
                let mask = x87::mmx_get(c, sn);
                masked_store(c, &m, &a.to_le_bytes(), &mask.to_le_bytes());
                return Ok(());
            }
            _ => return Err(Fault::InvalidOpcode),
        }
    };
    x87::mmx_set(c, dn, r);
    Ok(())
}

/// MMX instructions whose destination is not an MMX register: stores and moves out (MOVD/MOVQ
/// r/m, mm; MOVQ m64, mm; MOVQ2DQ; PEXTRW; PMOVMSKB) and CVTPI2PS/PD.
unsafe fn exec_other_dst(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let [d, src, third] = i.ops;
    let imm = if let Operand::Imm(v) = third {
        v as u8
    } else {
        0
    };
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match i.op {
            Op::MovdQ => {
                let v = get64(c, &src, i.size) & size_mask(i.size as u64);
                set(c, &d, i.size, v);
            }
            Op::MovqX => {
                let v = get64(c, &src, 8);
                match d {
                    Operand::Xmm(n) => c.xmm[n as usize] = [v, 0],
                    Operand::Mem(m) => mem::write(ea(c, &m), 8, v),
                    _ => return Err(Fault::InvalidOpcode),
                }
            }
            Op::Pextrw => {
                let v = get64(c, &src, 8);
                set(c, &d, 4, (v >> ((imm & 3) as u32 * 16)) & 0xffff);
            }
            Op::Pmovmskb => {
                let v = get64(c, &src, 8);
                let r = (0..8).fold(0, |r, k| r | ((v >> (8 * k + 7)) & 1) << k);
                set(c, &d, 4, r);
            }
            Op::Cvtpi(k @ (CvtPi::Pi2Ps | CvtPi::Pi2Pd)) => {
                let Operand::Xmm(n) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let b = get64(c, &src, 8);
                let (lo, hi) = (b as u32 as i32 as i64, (b >> 32) as u32 as i32 as i64);
                let x = &mut c.xmm[n as usize];
                if k == CvtPi::Pi2Ps {
                    // rounded by the host as CVTDQ2PS (PE collected from FPSR); the upper
                    // half is kept
                    x[0] = i_to_s(lo) as u64 | (i_to_s(hi) as u64) << 32;
                } else {
                    *x = [(lo as f64).to_bits(), (hi as f64).to_bits()];
                }
            }
            _ => return Err(Fault::InvalidOpcode),
        }
    }
    Ok(())
}
