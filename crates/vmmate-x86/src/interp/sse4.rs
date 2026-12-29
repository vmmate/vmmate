//! SSE4.1 / SSE4.2 (legacy encodings), CRC32, MOVBE and the XSAVE family (XGETBV, XSAVE,
//! XSAVEOPT, XSAVEC, XRSTOR). The lane computations here are shared with the VEX forms
//! (`avx.rs`), which apply them to each 128-bit lane.
//!
//! Written from the Intel SDM vol. 2 operation sections (and vol. 1 chapter 13 for the XSAVE
//! area).

use super::*;
use crate::decode::P4;

/// XCR0 as the emulator reports it: x87, SSE and AVX state.
pub const XCR0: u64 = 7;
/// XSAVE area layout (standard format): the legacy region, the header, the AVX component.
pub const XSAVE_HDR: u64 = 512;
pub const XSAVE_AVX: u64 = 576;
pub const XSAVE_SIZE: u32 = 832;

/// Whether the (legacy-encoded) `op` executes here.
pub(super) fn handles(op: Op) -> bool {
    matches!(
        op,
        Op::P4(_)
            | Op::Pmovx { .. }
            | Op::Ptest(_)
            | Op::Blend(_)
            | Op::Blendv(_)
            | Op::Round(_)
            | Op::Dp(_)
            | Op::Mpsadbw
            | Op::Phminposuw
            | Op::Insertps
            | Op::Extractps
            | Op::Pextr(_)
            | Op::Pinsr(_)
            | Op::Pcmpstr(_)
            | Op::Crc32
            | Op::Movbe
            | Op::Xgetbv
            | Op::Xsave(_)
            | Op::Xrstor
    )
}

/// Execute a legacy-encoded SSE4 / CRC32 / MOVBE / XSAVE instruction.
pub(super) unsafe fn exec(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let [d, src, third] = i.ops;
    let imm = if let Operand::Imm(v) = third {
        v as u8
    } else {
        0
    };
    let xd = |c: &CpuState| {
        if let Operand::Xmm(n) = d {
            c.xmm[n as usize]
        } else {
            [0, 0]
        }
    };
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match i.op {
            Op::Crc32 => {
                let v = get(c, &src, i.size);
                let Operand::Gpr { size: ds, .. } = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let acc = get(c, &d, 4) as u32;
                let r = crc32c(acc, v, i.size);
                set(c, &d, ds, r as u64);
            }
            Op::Movbe => {
                let v = get(c, &src, i.size);
                let r = match i.size {
                    2 => (v as u16).swap_bytes() as u64,
                    4 => (v as u32).swap_bytes() as u64,
                    _ => v.swap_bytes(),
                };
                set(c, &d, i.size, r);
            }
            Op::Xgetbv => {
                if crate::cpuid::trace_on() {
                    crate::cpuid::trace_xgetbv(c.gpr[reg::RCX] as u32, c.rip);
                }
                // as the profile's CPUID says: #UD without OSXSAVE (CPUID.1:ECX.27), else XCR0
                // with AVX state exactly when CPUID reports AVX
                let xcr0 = profile_xcr0(crate::cpuid::table())?;
                if c.gpr[reg::RCX] as u32 != 0 {
                    return Err(Fault::GeneralProtection);
                }
                c.gpr[reg::RAX] = xcr0 & 0xffff_ffff;
                c.gpr[reg::RDX] = xcr0 >> 32;
            }
            Op::Xsave(k) => xsave(c, &d, k, c.bits32 != 1 && i.size == 8)?,
            Op::Xrstor => xrstor(c, &d, c.bits32 != 1 && i.size == 8)?,
            Op::Pextr(_) | Op::Extractps => {
                let Operand::Xmm(sn) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                let (v, w) = extract(i.op, c.xmm[sn as usize], imm);
                // a register destination takes the zero-extended value (32 or 64 bits)
                let sz = match d {
                    Operand::Gpr { size, .. } => size,
                    _ => w,
                };
                set(c, &d, sz, v);
            }
            Op::Pinsr(w) => {
                let v = get(c, &src, w);
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                c.xmm[dn as usize] = insert(c.xmm[dn as usize], w, imm, v);
            }
            Op::Pmovx { signed, from, to } => {
                let b = xget_raw(c, &src)?;
                let Operand::Xmm(dn) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                c.xmm[dn as usize] = pmovx(b, signed, from, to, 0);
            }
            Op::Ptest(k) => {
                let a = xd(c);
                let b = xget(c, &src)?;
                let f = ptest([a], [b], k);
                c.flags.set_bits(fl::ARITH, f);
            }
            Op::Pcmpstr(k) => {
                let a = xd(c);
                // no alignment requirement (SDM: PCMPxSTRx do not #GP on a misaligned m128;
                // emu-next review: the JIT's PCMPISTRI never did)
                let b = xget_raw(c, &src)?;
                pcmpstr(c, k, i.size, a, b, imm, false);
            }
            _ => {
                let a = xd(c);
                let b = xget(c, &src)?;
                // INSERTPS from memory: the m32 itself, whatever imm8[7:6] says
                let imm = if i.op == Op::Insertps && matches!(src, Operand::Mem(_)) {
                    imm & 0x3f
                } else {
                    imm
                };
                let r = lane_op(i.op, a, b, imm, c.xmm[0], c.mxcsr);
                if let Operand::Xmm(n) = d {
                    c.xmm[n as usize] = r;
                }
            }
        }
    }
    Ok(())
}

/// CRC32C (Castagnoli, reflected) of the low `size` bytes of `v` onto `acc`: the host's
/// CRC32C instructions compute exactly x86's CRC32.
fn crc32c(acc: u32, v: u64, size: u8) -> u32 {
    let mut r = acc;
    // SAFETY: the CRC32 instructions only compute (FEAT_CRC32, every Apple core has it).
    unsafe {
        match size {
            1 => {
                std::arch::asm!("crc32cb {r:w}, {r:w}, {v:w}", r = inout(reg) r, v = in(reg) v as u32)
            }
            2 => {
                std::arch::asm!("crc32ch {r:w}, {r:w}, {v:w}", r = inout(reg) r, v = in(reg) v as u32)
            }
            4 => {
                std::arch::asm!("crc32cw {r:w}, {r:w}, {v:w}", r = inout(reg) r, v = in(reg) v as u32)
            }
            _ => std::arch::asm!("crc32cx {r:w}, {r:w}, {v:x}", r = inout(reg) r, v = in(reg) v),
        }
    }
    r
}

/// PEXTRB/W/D/Q and EXTRACTPS: the selected lane's value and width.
pub(super) fn extract(op: Op, x: [u64; 2], imm: u8) -> (u64, u8) {
    let w = match op {
        Op::Pextr(w) => w,
        _ => 4,
    };
    let k = imm as usize & (16 / w as usize - 1);
    (lane(x, w, k), w)
}

/// PINSRB/D/Q: `x` with lane `imm` (modulo the lane count) replaced by `v`.
pub(super) fn insert(x: [u64; 2], w: u8, imm: u8, v: u64) -> [u64; 2] {
    let mut r = x;
    set_lane(&mut r, w, imm as usize & (16 / w as usize - 1), v);
    r
}

/// PMOVSX/ZX of the source bytes (`b`: the low 16 bytes of the source; `part` selects which
/// 16-byte half of the 256-bit result, 0 for the low one).
pub(super) fn pmovx(b: [u64; 2], signed: bool, from: u8, to: u8, part: usize) -> [u64; 2] {
    let n = 16 / to as usize;
    let mut r = [0u64; 2];
    for k in 0..n {
        let x = lane(b, from, part * n + k);
        let v = if signed {
            sext(x, from as u64) & size_mask(to as u64)
        } else {
            x
        };
        set_lane(&mut r, to, k, v);
    }
    r
}

/// PTEST (0) / VTESTPS (4) / VTESTPD (8) flags over all lanes of `a` and `b`.
pub(super) fn ptest(
    a: impl IntoIterator<Item = [u64; 2]>,
    b: impl IntoIterator<Item = [u64; 2]>,
    k: u8,
) -> u64 {
    let m = match k {
        4 => 0x8000_0000_8000_0000u64,
        8 => 0x8000_0000_0000_0000,
        _ => u64::MAX,
    };
    let (mut and, mut andn) = (0u64, 0u64);
    for (x, y) in a.into_iter().zip(b) {
        for h in 0..2 {
            and |= x[h] & y[h] & m;
            andn |= !x[h] & y[h] & m;
        }
    }
    let mut f = 0;
    if and == 0 {
        f |= fl::ZF;
    }
    if andn == 0 {
        f |= fl::CF;
    }
    f
}

fn f32s(v: [u64; 2]) -> [u32; 4] {
    [
        v[0] as u32,
        (v[0] >> 32) as u32,
        v[1] as u32,
        (v[1] >> 32) as u32,
    ]
}

fn from32(x: [u32; 4]) -> [u64; 2] {
    [
        x[0] as u64 | (x[1] as u64) << 32,
        x[2] as u64 | (x[3] as u64) << 32,
    ]
}

/// ROUNDPS/PD/SS/SD of one element: rounding mode `rc` (0 nearest even, 1 down, 2 up, 3 toward
/// zero), PE unless `no_pe`; an SNaN raises IE and comes back quieted.
fn round32(x: u32, rc: u8, no_pe: bool) -> u32 {
    // DAZ: a denormal is a zero (no PE)
    let x = daz32(x);
    let f = f32::from_bits(x);
    if f.is_nan() {
        if x & 0x40_0000 == 0 {
            raise_mx(MX_IE);
        }
        return x | 0x40_0000;
    }
    let r = match rc & 3 {
        0 => f.round_ties_even(),
        1 => f.floor(),
        2 => f.ceil(),
        _ => f.trunc(),
    };
    if r != f && !no_pe {
        raise_mx(MX_PE);
    }
    r.to_bits()
}

fn round64(x: u64, rc: u8, no_pe: bool) -> u64 {
    let x = daz64(x);
    let f = f64::from_bits(x);
    if f.is_nan() {
        if x & 0x8_0000_0000_0000 == 0 {
            raise_mx(MX_IE);
        }
        return x | 0x8_0000_0000_0000;
    }
    let r = match rc & 3 {
        0 => f.round_ties_even(),
        1 => f.floor(),
        2 => f.ceil(),
        _ => f.trunc(),
    };
    if r != f && !no_pe {
        raise_mx(MX_PE);
    }
    r.to_bits()
}

/// The SSE4 lane operation `op` on a 128-bit lane: `a` the destination's old value (VEX: the
/// vreg lane), `b` the source's, `imm` the immediate (already this lane's part of it), `x0`
/// the BLENDV mask lane, `mxcsr` for ROUND's MXCSR-rounding mode.
pub(super) fn lane_op(
    op: Op,
    a: [u64; 2],
    b: [u64; 2],
    imm: u8,
    x0: [u64; 2],
    mxcsr: u32,
) -> [u64; 2] {
    let sx = |x: u64, w: u8| sext(x, w as u64) as i64;
    match op {
        Op::P4(p) => match p {
            P4::MinS(w) => map_lanes(a, b, w, |x, y| if sx(x, w) < sx(y, w) { x } else { y }),
            P4::MaxS(w) => map_lanes(a, b, w, |x, y| if sx(x, w) > sx(y, w) { x } else { y }),
            P4::MinU(w) => map_lanes(a, b, w, |x, y| x.min(y)),
            P4::MaxU(w) => map_lanes(a, b, w, |x, y| x.max(y)),
            P4::MulLo32 => map_lanes(a, b, 4, |x, y| (x as u32).wrapping_mul(y as u32) as u64),
            P4::MulDq => [
                (a[0] as u32 as i32 as i64).wrapping_mul(b[0] as u32 as i32 as i64) as u64,
                (a[1] as u32 as i32 as i64).wrapping_mul(b[1] as u32 as i32 as i64) as u64,
            ],
            P4::CmpEq64 => map_lanes(a, b, 8, |x, y| if x == y { u64::MAX } else { 0 }),
            P4::CmpGt64 => map_lanes(
                a,
                b,
                8,
                |x, y| {
                    if (x as i64) > (y as i64) { u64::MAX } else { 0 }
                },
            ),
            P4::PackUs32 => {
                let mut r = [0u64; 2];
                for k in 0..4 {
                    set_lane(&mut r, 2, k, sat_u(sx(lane(a, 4, k), 4), 2));
                    set_lane(&mut r, 2, k + 4, sat_u(sx(lane(b, 4, k), 4), 2));
                }
                r
            }
            P4::ShlE(w) => map_lanes(a, b, w, |x, y| {
                if y >= w as u64 * 8 {
                    0
                } else {
                    (x << y) & size_mask(w as u64)
                }
            }),
            P4::ShrE(w) => map_lanes(a, b, w, |x, y| if y >= w as u64 * 8 { 0 } else { x >> y }),
            P4::SarE(w) => map_lanes(a, b, w, |x, y| {
                (sx(x, w) >> y.min(w as u64 * 8 - 1)) as u64 & size_mask(w as u64)
            }),
        },
        Op::Blend(w) => {
            let mut r = a;
            for k in 0..16 / w as usize {
                if imm >> k & 1 != 0 {
                    set_lane(&mut r, w, k, lane(b, w, k));
                }
            }
            r
        }
        Op::Blendv(w) => {
            let mut r = a;
            for k in 0..16 / w as usize {
                if lane(x0, w, k) >> (w * 8 - 1) & 1 != 0 {
                    set_lane(&mut r, w, k, lane(b, w, k));
                }
            }
            r
        }
        Op::Round(ty) => {
            let rc = if imm & 4 != 0 {
                (mxcsr >> 13) as u8 & 3
            } else {
                imm & 3
            };
            let no_pe = imm & 8 != 0;
            match ty {
                FpTy::Ps => map_lanes(b, b, 4, |x, _| round32(x as u32, rc, no_pe) as u64),
                FpTy::Pd => map_lanes(b, b, 8, |x, _| round64(x, rc, no_pe)),
                FpTy::Ss => {
                    let mut r = a;
                    set_lane(&mut r, 4, 0, round32(b[0] as u32, rc, no_pe) as u64);
                    r
                }
                FpTy::Sd => [round64(b[0], rc, no_pe), a[1]],
            }
        }
        Op::Dp(false) => {
            let (x, y) = (f32s(a), f32s(b));
            let mut t = [0u32; 4];
            for k in 0..4 {
                if imm >> (4 + k) & 1 != 0 {
                    t[k] = f32_op(FpOp::Mul, x[k], y[k]);
                }
            }
            let t2 = f32_op(FpOp::Add, t[0], t[1]);
            let t3 = f32_op(FpOp::Add, t[2], t[3]);
            let t4 = f32_op(FpOp::Add, t2, t3);
            let mut r = [0u32; 4];
            for (k, v) in r.iter_mut().enumerate() {
                if imm >> k & 1 != 0 {
                    *v = t4;
                }
            }
            from32(r)
        }
        Op::Dp(true) => {
            let t0 = if imm & 0x10 != 0 {
                f64_op(FpOp::Mul, a[0], b[0])
            } else {
                0
            };
            let t1 = if imm & 0x20 != 0 {
                f64_op(FpOp::Mul, a[1], b[1])
            } else {
                0
            };
            let s = f64_op(FpOp::Add, t0, t1);
            [
                if imm & 1 != 0 { s } else { 0 },
                if imm & 2 != 0 { s } else { 0 },
            ]
        }
        Op::Mpsadbw => {
            let (x, y) = (xmm_bytes(a), xmm_bytes(b));
            let o1 = (imm as usize >> 2 & 1) * 4;
            let o2 = (imm as usize & 3) * 4;
            let mut r = [0u64; 2];
            for k in 0..8 {
                let s: u64 = (0..4)
                    .map(|j| (x[o1 + k + j] as i64 - y[o2 + j] as i64).unsigned_abs())
                    .sum();
                set_lane(&mut r, 2, k, s);
            }
            r
        }
        Op::Phminposuw => {
            let mut best = (lane(b, 2, 0), 0u64);
            for k in 1..8 {
                let v = lane(b, 2, k);
                if v < best.0 {
                    best = (v, k as u64);
                }
            }
            [best.0 | best.1 << 16, 0]
        }
        Op::Insertps => {
            let s = lane(b, 4, (imm >> 6) as usize & 3);
            let mut r = a;
            set_lane(&mut r, 4, (imm >> 4) as usize & 3, s);
            for k in 0..4 {
                if imm >> k & 1 != 0 {
                    set_lane(&mut r, 4, k, 0);
                }
            }
            r
        }
        _ => a,
    }
}

// ---- SSE4.2 string compares ----

/// PCMPESTRI/ESTRM/ISTRI/ISTRM (`k`: bit 0 mask output, bit 1 implicit lengths) of `a`
/// (xmm1) and `b` (xmm2/m128) with control `imm`; `size` 8: REX.W (RAX/RDX lengths). Sets
/// ECX or XMM0 (`vex`: a VEX form, which zeroes YMM0's upper half) and the flags.
pub(super) fn pcmpstr(
    c: &mut CpuState,
    k: u8,
    size: u8,
    a: [u64; 2],
    b: [u64; 2],
    imm: u8,
    vex: bool,
) {
    let words = imm & 1 != 0;
    let signed = imm & 2 != 0;
    let n = if words { 8 } else { 16 };
    let w = if words { 2 } else { 1 };
    let elem = |v: [u64; 2], i: usize| -> i64 {
        let x = lane(v, w, i);
        if signed {
            sext(x, w as u64) as i64
        } else {
            x as i64
        }
    };
    let implicit = k & 2 != 0;
    let len = |v: [u64; 2], reg: usize| -> usize {
        if implicit {
            (0..n).find(|&i| lane(v, w, i) == 0).unwrap_or(n)
        } else {
            let r = c.gpr[reg];
            let l = if size == 8 {
                r as i64
            } else {
                r as u32 as i32 as i64
            };
            (l.unsigned_abs().min(n as u64)) as usize
        }
    };
    let la = len(a, reg::RAX);
    let lb = len(b, reg::RDX);
    let agg = (imm >> 2) & 3;
    // the comparison matrix BoolRes[j][i]: b element i against a element j, with the
    // "invalid element" overrides of SDM table 4-7
    let mut res1: u32 = 0;
    for i in 0..n {
        let bit = match agg {
            // equal any
            0 => (0..la).any(|j| elem(a, j) == elem(b, i)) && i < lb,
            // ranges: a holds (low, high) pairs
            1 => {
                i < lb
                    && (0..la / 2 * 2).step_by(2).any(|j| {
                        let lo = elem(a, j);
                        let hi = elem(a, j + 1);
                        lo <= elem(b, i) && elem(b, i) <= hi
                    })
            }
            // equal each
            2 => match (i < la, i < lb) {
                (true, true) => elem(a, i) == elem(b, i),
                (false, false) => true,
                _ => false,
            },
            // equal ordered: a is a substring of b at i
            _ => (0..n - i).all(|j| match (j < la, i + j < lb) {
                (false, _) => true,
                (true, false) => false,
                (true, true) => elem(a, j) == elem(b, i + j),
            }),
        };
        if bit {
            res1 |= 1 << i;
        }
    }
    let full = if n == 16 { 0xffffu32 } else { 0xff };
    let res2 = match (imm >> 4) & 3 {
        1 => !res1 & full,
        3 => res1 ^ ((1u32 << lb) - 1) & full,
        _ => res1,
    };
    if k & 1 == 0 {
        let idx = if res2 == 0 {
            n as u32
        } else if imm & 0x40 != 0 {
            31 - res2.leading_zeros()
        } else {
            res2.trailing_zeros()
        };
        c.gpr[reg::RCX] = idx as u64;
    } else {
        let m = if imm & 0x40 != 0 {
            let mut r = [0u64; 2];
            for i in 0..n {
                if res2 >> i & 1 != 0 {
                    set_lane(&mut r, w, i, size_mask(w as u64));
                }
            }
            r
        } else {
            [res2 as u64, 0]
        };
        c.xmm[0] = m;
        if vex {
            c.ymmh[0] = [0, 0];
        }
    }
    let mut f = 0;
    if res2 != 0 {
        f |= fl::CF;
    }
    if lb < n {
        f |= fl::ZF;
    }
    if la < n {
        f |= fl::SF;
    }
    if res2 & 1 != 0 {
        f |= fl::OF;
    }
    c.flags.set_bits(fl::ARITH, f);
}

// ---- XSAVE ----

/// The XCR0 the XSAVE family runs with under profile `t`, as XGETBV reports it: #UD without
/// OSXSAVE (CPUID.1:ECX.27; `VMMATE_X86_AVX=0`, legacy and sse42 profiles), x87|SSE without
/// AVX, else [`XCR0`].
pub fn profile_xcr0(t: &crate::cpuid::Table) -> Result<u64, Fault> {
    if t.l1_ecx & (1 << 27) == 0 {
        return Err(Fault::InvalidOpcode);
    }
    Ok(crate::cpuid::xstate_features(t))
}

/// Requested-feature bitmap: XCR0 & EDX:EAX.
fn rfbm(c: &CpuState, xcr0: u64) -> u64 {
    xcr0 & ((c.gpr[reg::RDX] << 32) | (c.gpr[reg::RAX] & 0xffff_ffff))
}

fn xsave_base(c: &CpuState, d: &Operand) -> Result<u64, Fault> {
    let Operand::Mem(m) = d else {
        return Err(Fault::InvalidOpcode);
    };
    let a = ea(c, m);
    if a & 63 != 0 {
        return Err(Fault::GeneralProtection);
    }
    Ok(a)
}

/// XSAVE (0), XSAVEOPT (1: as XSAVE; every component counts as modified), XSAVEC (2: the
/// compacted form, whose layout equals the standard one for x87, SSE and AVX). Every
/// component counts as in use (XINUSE = XCR0). `wide`: the REX.W form (64-bit FIP and FDP).
unsafe fn xsave(c: &mut CpuState, d: &Operand, k: u8, wide: bool) -> Result<(), Fault> {
    let xcr0 = profile_xcr0(crate::cpuid::table())?;
    let a = xsave_base(c, d)?;
    let rf = rfbm(c, xcr0);
    let nx = if c.bits32 == 1 { 8 } else { 16 };
    let mut img = crate::x87::fxsave_image(c, nx);
    crate::x87::fx_pointers_into(c, &mut img, wide);
    // SAFETY: the 64-byte-aligned XSAVE area at `a`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        // (a fault part way restarts the instruction, which writes everything again)
        let hdr = mem::read(a + XSAVE_HDR, 8);
        let w8 = |o: usize| u64::from_le_bytes(img[o..o + 8].try_into().unwrap_or([0; 8]));
        if rf & 1 != 0 {
            // x87: bytes 0..23 and the register images (32..159)
            for o in (0..24).step_by(8).chain((32..160).step_by(8)) {
                mem::write(a + o as u64, 8, w8(o));
            }
        }
        if rf & 6 != 0 {
            // MXCSR and MXCSR_MASK
            mem::write(a + 24, 8, w8(24));
        }
        if rf & 2 != 0 {
            for o in (160..160 + 16 * nx).step_by(8) {
                mem::write(a + o as u64, 8, w8(o));
            }
        }
        if rf & 4 != 0 {
            for r in 0..nx {
                mem::write128(a + XSAVE_AVX + 16 * r as u64, c.ymmh[r]);
            }
        }
        if k == 2 {
            mem::write(a + XSAVE_HDR, 8, rf);
            mem::write(a + XSAVE_HDR + 8, 8, rf | 1 << 63);
        } else {
            // XSTATE_BV: the requested components (all in use), the others' bits kept within
            // XCR0, the rest cleared (as Rosetta 2 writes it, 2026-10-20); XCOMP_BV untouched
            mem::write(a + XSAVE_HDR, 8, (hdr & xcr0 & !rf) | rf);
        }
    }
    Ok(())
}

/// XRSTOR: the standard or (XCOMP_BV bit 63) the compacted form. Components in RFBM whose
/// XSTATE_BV bit is clear are put in their initial state. `wide`: as [`xsave`].
unsafe fn xrstor(c: &mut CpuState, d: &Operand, wide: bool) -> Result<(), Fault> {
    let xcr0 = profile_xcr0(crate::cpuid::table())?;
    let a = xsave_base(c, d)?;
    let rf = rfbm(c, xcr0);
    let nx = if c.bits32 == 1 { 8 } else { 16 };
    // SAFETY: the 64-byte-aligned XSAVE area at `a`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        let bv = mem::read(a + XSAVE_HDR, 8);
        let comp = mem::read(a + XSAVE_HDR + 8, 8);
        let compacted = comp >> 63 != 0;
        // header checks (#GP): unsupported XSTATE_BV bits; for the standard form XCOMP_BV and
        // the reserved bytes 16..63 zero; for the compacted form XCOMP_BV within XCR0 and
        // XSTATE_BV within XCOMP_BV
        if bv & !xcr0 != 0 {
            return Err(Fault::GeneralProtection);
        }
        if compacted {
            if comp & !(xcr0 | 1 << 63) != 0 || bv & !comp != 0 {
                return Err(Fault::GeneralProtection);
            }
        } else if comp != 0 {
            return Err(Fault::GeneralProtection);
        }
        // (SDM vol. 1 13.8.1: the standard form checks bytes 16..23, the compacted 16..63)
        for o in (16..if compacted { 64 } else { 24 }).step_by(8) {
            if mem::read(a + XSAVE_HDR + o, 8) != 0 {
                return Err(Fault::GeneralProtection);
            }
        }
        // the components in memory, read before any state changes
        let mut img = [0u8; 512];
        for k in 0..64 {
            img[8 * k..8 * k + 8].copy_from_slice(&mem::read(a + 8 * k as u64, 8).to_le_bytes());
        }
        let mut hi = [[0u64; 2]; 16];
        if rf & 4 != 0 && bv & 4 != 0 {
            for (r, h) in hi.iter_mut().enumerate().take(nx) {
                *h = mem::read128(a + XSAVE_AVX + 16 * r as u64);
            }
        }
        // MXCSR: from memory when SSE or AVX is requested, in both forms (Rosetta 2 loads it
        // for a compacted image whose XSTATE_BV is 0 too, 2026-10-20)
        let load_mxcsr = rf & 6 != 0;
        let mx = u32::from_le_bytes([img[24], img[25], img[26], img[27]]);
        if load_mxcsr && mx & !0xffff != 0 {
            return Err(Fault::GeneralProtection);
        }
        // merge into the current FXSAVE image, then load it
        let mut cur = crate::x87::fxsave_image(c, nx);
        if rf & 1 != 0 {
            if bv & 1 != 0 {
                cur[0..24].copy_from_slice(&img[0..24]);
                cur[32..160].copy_from_slice(&img[32..160]);
            } else {
                // the initial x87 state: FCW 0x37F, everything else zero, all tags empty
                cur[0..24].fill(0);
                cur[0] = 0x7f;
                cur[1] = 0x03;
                cur[32..160].fill(0);
            }
        }
        if load_mxcsr {
            cur[24..28].copy_from_slice(&img[24..28]);
        }
        if rf & 2 != 0 {
            if bv & 2 != 0 {
                cur[160..160 + 16 * nx].copy_from_slice(&img[160..160 + 16 * nx]);
            } else {
                cur[160..160 + 16 * nx].fill(0);
            }
        }
        crate::x87::load_fxsave_image(c, &cur, nx);
        if rf & 1 != 0 {
            crate::x87::load_fx_pointers(c, &cur, wide);
        }
        if rf & 1 != 0 && bv & 1 == 0 {
            crate::x87::finit(c);
            c.x87_cw_sw = 0x037f;
        }
        if rf & 4 != 0 {
            c.ymmh[..nx].copy_from_slice(&hi[..nx]);
        }
    }
    Ok(())
}
