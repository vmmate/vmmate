//! x87 floating point (i386 guests; 64-bit code may use it too).
//!
//! Registers are kept as `f64` (generated code computes on them: Windows starts 32-bit
//! threads with the precision control at 53 bits, control word 0x027F), plus the exact 80-bit
//! value of every register the double does not represent (`X87::exact_m`/`exact_se`, the
//! "kept" value): FLD m80 and FILD m64 of values beyond a double, results rounded to 64 bits
//! or beyond the double exponent range, the FLDPI-style constants. 80-bit values are
//! converted on load/store (FLD/FSTP m80, FSAVE/FXSAVE images, the i386 `CONTEXT`). The
//! decoder hands every D8..DF escape it does not map to a dedicated [`Op`] to [`exec`] as
//! `Op::X87(code)`: `code = (escape & 7) << 8 | modrm`; for memory forms the modrm's mod/rm
//! bits are not meaningful (the memory operand is `ops[0]`, its `size` the access size).
//!
//! Precision model (exact since emu-3, 2026-10-22; [`f80`]):
//! - FADD/FSUB/FMUL/FDIV (all forms) and FSQRT compute the exact result and round it once to
//!   the precision control's width (24, 53 or 64 bits; the reserved PC = 01 as 64) by the
//!   rounding control, in the 15-bit exponent range: a double overflow is no overflow in the
//!   register (OE at the narrowing store), a result below the double range stays normal.
//!   Operands are the registers' exact values. PE, UE (tiny after rounding and inexact), OE,
//!   C1 (rounded up) as x86; the masked responses (denormal results, the largest finite value
//!   or the infinity on overflow by RC).
//! - Compares, FIST/FISTP/FISTTP, FRNDINT, FCHS/FABS, register moves and FCMOV use or keep
//!   the exact values; FST/FSTP m32/m64 round a kept value by RC to the format.
//! - FLD m80 and FILD m64 keep what they load exactly, so FSTP m80 / FISTP m64 copies are
//!   bit-exact (memory moves through the FPU).
//! - FLD1/FLDL2T/FLDL2E/FLDPI/FLDLG2/FLDLN2/FLDZ load the 64-bit constants rounded by RC (no
//!   flag; PE comes with the narrowing store).
//! - Transcendentals, FSCALE, FXTRACT, FPREM/FPREM1 and FBSTP work on the doubles. FSIN, FCOS,
//!   FSINCOS and FPTAN reduce by the x87's own 66-bit pi below 2^40 ([`trig`], within 0.85 ulp
//!   of the x87's values; the JIT computes the same bits), above that the host libm reduces
//!   exactly (a deviation from 2^40 to 2^63); the other transcendentals use the host libm
//!   (within ~1 ulp of double).
//!
//! Exceptions: the status-word flags (IE, DE, ZE, OE, UE, PE, SF) and C1 are maintained; an
//! unmasked exception sets ES and B. Without `CpuState::fpx` (VMMATE_X86_FP_EXCEPTIONS, off by
//! default) every response is the masked one and nothing is delivered; FIP, FDP and FOP are
//! stored as zero. With it, [`exec_fpx`] applies the unmasked responses, records FIP, FDP and
//! FOP, and the next waiting instruction delivers #MF ([`crate::fpx`]; audit D4).
//!
//! Written from the Intel SDM vol. 1 ch. 4 and 8 and vol. 2.

pub mod dd;
pub mod f80;
pub mod trig;

/// F2XM1 and FYL2X computed in double-double from the 80-bit operands and rounded to the 64-bit
/// extended format (x87's precision for transcendentals, whatever PC says), instead of in
/// doubles: an x87 C runtime's pow(10, 2) chain (FYL2X, FRNDINT, F2XM1, FSCALE) then gives 100,
/// not 99.99999999999997. Off by default; xtajit sets it from
/// `VMMATE_X86_X87_TRANS80=1`.
pub static X87_TRANS80: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

use crate::decode::{Inst, Op, Operand};
use crate::flags::cc;
use crate::interp::{Fault, ea};
use crate::mem;
use crate::state::{CpuState, fl};
use f80::Val;
use std::cell::Cell;

/// x87 register stack and the state not kept in [`CpuState::x87_cw_sw`] (control word in the
/// low 16 bits, status word in the high 16; the status word's TOP field mirrors `top`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct X87 {
    /// Physical registers R0..R7 (ST(i) = `st[(top + i) & 7]`).
    pub st: [f64; 8],
    /// Index of ST(0) (0..7).
    pub top: u32,
    /// Bit `k` set: physical register `k` is valid (abridged tag word, as in FXSAVE).
    pub tags: u32,
    /// Exact values of registers the double does not represent (the "kept" values: FILD m64 /
    /// FLD m80 loads, results rounded to 64 bits or beyond the double range, the FLD constants;
    /// moves, FXCH, FCHS/FABS carry them; see "Exact 64-bit integer and 80-bit moves" below):
    /// `exact_m[k]` is the i64 (`exact_mask` bit `8 + k`) or the 80-bit significand with
    /// `exact_se[k]` its sign/exponent (bit `k`). Generated code reads, moves and clears these
    /// too.
    pub exact_m: [u64; 8],
    pub exact_se: [u16; 8],
    pub exact_mask: u32,
    /// XPERF-MMXLAZY (`Config::mmx_lazy`): bit `k` set: `st[k]` may be stale, generated MMX
    /// code wrote `exact_m[k]` without its double (see "MMX aliasing" below). Meaningful only
    /// while register `k` keeps an 80-bit value with sign/exponent all ones; [`mmx_sync`]
    /// clears it, and so does every write of the register's double (`shadow_clear`: x87 code,
    /// FRSTOR/FXRSTOR/XRSTOR and the CONTEXT loads).
    pub st_stale: u32,
}

impl X87 {
    pub const fn new() -> Self {
        X87 {
            st: [0.0; 8],
            top: 0,
            tags: 0,
            exact_m: [0; 8],
            exact_se: [0; 8],
            exact_mask: 0,
            st_stale: 0,
        }
    }
}

/// Byte offsets within [`X87`] (generated code).
pub mod x87off {
    pub const ST: u32 = 0;
    pub const TOP: u32 = 64;
    pub const TAGS: u32 = 68;
    pub const EXACT_M: u32 = 72;
    pub const EXACT_SE: u32 = 136;
    pub const EXACT_MASK: u32 = 152;
    pub const ST_STALE: u32 = 156;
}

const _: () = {
    assert!(std::mem::offset_of!(X87, top) == x87off::TOP as usize);
    assert!(std::mem::offset_of!(X87, tags) == x87off::TAGS as usize);
    assert!(std::mem::offset_of!(X87, exact_m) == x87off::EXACT_M as usize);
    assert!(std::mem::offset_of!(X87, exact_se) == x87off::EXACT_SE as usize);
    assert!(std::mem::offset_of!(X87, exact_mask) == x87off::EXACT_MASK as usize);
    assert!(std::mem::offset_of!(X87, st_stale) == x87off::ST_STALE as usize);
    assert!(std::mem::size_of::<X87>() == x87off::ST_STALE as usize + 4);
};

impl Default for X87 {
    fn default() -> Self {
        Self::new()
    }
}

/// Status word bits.
pub mod sw {
    pub const IE: u16 = 1 << 0;
    pub const DE: u16 = 1 << 1;
    pub const ZE: u16 = 1 << 2;
    pub const OE: u16 = 1 << 3;
    pub const UE: u16 = 1 << 4;
    pub const PE: u16 = 1 << 5;
    pub const SF: u16 = 1 << 6;
    pub const ES: u16 = 1 << 7;
    pub const C0: u16 = 1 << 8;
    pub const C1: u16 = 1 << 9;
    pub const C2: u16 = 1 << 10;
    pub const TOP: u16 = 7 << 11;
    pub const C3: u16 = 1 << 14;
    pub const B: u16 = 1 << 15;
    pub const CC: u16 = C0 | C1 | C2 | C3;
}

/// The "real indefinite" QNaN (negative, quiet bit only) as a double.
pub const INDEFINITE: f64 = f64::from_bits(0xfff8_0000_0000_0000);

const QUIET: u64 = 1 << 51;
const FRAC: u64 = (1 << 52) - 1;
const SIGN: u64 = 1 << 63;

/// Comparison results in C3/C2/C0.
const CMP_GT: u16 = 0;
const CMP_LT: u16 = sw::C0;
const CMP_EQ: u16 = sw::C3;
const CMP_UN: u16 = sw::C3 | sw::C2 | sw::C0;

// ---------------------------------------------------------------------------------------------
// Status word / stack primitives

#[inline]
fn cw(c: &CpuState) -> u16 {
    c.x87_cw_sw as u16
}

#[inline]
fn get_sw(c: &CpuState) -> u16 {
    (c.x87_cw_sw >> 16) as u16
}

#[inline]
fn put_sw(c: &mut CpuState, v: u16) {
    c.x87_cw_sw = (c.x87_cw_sw & 0xffff) | (v as u32) << 16;
}

/// Replace the status-word bits in `mask` with `val`.
#[inline]
fn sw_set(c: &mut CpuState, mask: u16, val: u16) {
    let s = get_sw(c);
    put_sw(c, (s & !mask) | (val & mask));
}

thread_local! {
    /// The flags the x87 instruction being executed has raised, masked or not (collected only
    /// with `CpuState::fpx` on; [`exec_fpx`] resets it).
    static RAISED: Cell<u16> = const { Cell::new(0) };
}

/// Record exception flags; ES and B when one is unmasked. The response is the masked one;
/// with `CpuState::fpx` on, [`exec_fpx`] turns it into the unmasked one afterwards.
#[inline]
fn raise(c: &mut CpuState, e: u16) {
    let mut s = get_sw(c) | e;
    if e & !cw(c) & 0x3f != 0 {
        s |= sw::ES | sw::B;
    }
    put_sw(c, s);
    if c.fpx != 0 {
        RAISED.set(RAISED.get() | e);
    }
}

/// `CpuState::fpx` is on and the control word leaves a class of `e` unmasked.
#[inline]
fn unmasked(c: &CpuState, e: u16) -> bool {
    c.fpx != 0 && e & !cw(c) & 0x3f != 0
}

/// A memory destination is not written (and the stack not popped): with `CpuState::fpx` on, the
/// instruction raised an unmasked exception other than precision (measured, hw-mf-amd-epyc.txt).
#[inline]
fn held(c: &CpuState) -> bool {
    c.fpx != 0 && RAISED.get() & !cw(c) & (sw::IE | sw::DE | sw::ZE | sw::OE | sw::UE) != 0
}

#[inline]
fn set_top(c: &mut CpuState, t: u32) {
    c.x87.top = t & 7;
    sw_set(c, sw::TOP, ((t & 7) as u16) << 11);
}

#[inline]
fn phys(c: &CpuState, i: u32) -> usize {
    ((c.x87.top + i) & 7) as usize
}

#[inline]
fn is_valid(c: &CpuState, i: u32) -> bool {
    c.x87.tags >> phys(c, i) & 1 != 0
}

/// Read ST(i); an empty register is a stack underflow (IE|SF, C1 = 0) and reads as the real
/// indefinite (the masked response).
#[inline]
fn st(c: &mut CpuState, i: u32) -> f64 {
    let p = phys(c, i);
    if c.x87.tags >> p & 1 != 0 {
        c.x87.st[p]
    } else {
        sw_set(c, sw::C1, 0);
        raise(c, sw::IE | sw::SF);
        INDEFINITE
    }
}

#[inline]
fn set_st(c: &mut CpuState, i: u32, v: f64) {
    let p = phys(c, i);
    c.x87.st[p] = v;
    c.x87.tags |= 1 << p;
    shadow_clear(c, p);
}

// ---------------------------------------------------------------------------------------------
// Exact 64-bit integer and 80-bit moves through the stack
//
// Registers are doubles, but code moves 8- and 10-byte data through the FPU: copy routines
// move 8 bytes at a time with FILD m64 / FISTP m64, and compilers copy 80-bit
// variables with FLD m80 / FSTP m80. A double cannot hold every 64-bit integer, so such copies
// corrupted the low bits (an installer turned "C:\apps" into "D:\appt"). The value an
// FILD m64 / FLD m80 loaded is kept here, exactly, per physical register; a store of a register
// whose double still equals it writes the exact value. Any other write to the register drops it.

#[inline]
fn shadow_clear(c: &mut CpuState, p: usize) {
    c.x87.exact_mask &= !(0x101 << p);
    // (XPERF-MMXLAZY: a register written here holds its own double, nothing to recompute)
    c.x87.st_stale &= !(1 << p);
}

/// Keep the exact 80-bit value `raw` of physical register `p`.
fn shadow_set(c: &mut CpuState, p: usize, raw: [u8; 10]) {
    c.x87.exact_m[p] = u64::from_le_bytes(raw[..8].try_into().unwrap());
    c.x87.exact_se[p] = u16::from_le_bytes([raw[8], raw[9]]);
    c.x87.exact_mask = (c.x87.exact_mask & !(0x100 << p)) | 1 << p;
}

/// Keep the exact integer `v` of physical register `p` (FILD m64).
fn shadow_set_int(c: &mut CpuState, p: usize, v: i64) {
    c.x87.exact_m[p] = v as u64;
    c.x87.exact_mask = (c.x87.exact_mask & !(1 << p)) | 0x100 << p;
}

/// The exact value kept for physical register `p`, as 80 bits.
fn shadow_raw(c: &CpuState, p: usize) -> Option<[u8; 10]> {
    let m = c.x87.exact_mask;
    if m >> 8 >> p & 1 != 0 {
        Some(i64_to_ext80(c.x87.exact_m[p] as i64))
    } else if m >> p & 1 != 0 {
        let mut b = [0u8; 10];
        b[..8].copy_from_slice(&c.x87.exact_m[p].to_le_bytes());
        b[8..].copy_from_slice(&c.x87.exact_se[p].to_le_bytes());
        Some(b)
    } else {
        None
    }
}

/// The exact 80-bit value of ST(0) if it is still what FILD m64 / FLD m80 loaded.
fn shadow_of_st0(c: &CpuState) -> Option<[u8; 10]> {
    let p = phys(c, 0);
    let raw = shadow_raw(c, p)?;
    let x = c.x87.st[p];
    let y = ext80_to_f64(&raw);
    (c.x87.tags >> p & 1 != 0 && (x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())))
        .then_some(raw)
}

/// An i64 as an exact 80-bit extended value.
fn i64_to_ext80(v: i64) -> [u8; 10] {
    let mut b = [0u8; 10];
    if v == 0 {
        return b;
    }
    let neg = v < 0;
    let m = v.unsigned_abs();
    let lz = m.leading_zeros();
    let mant = m << lz;
    let exp = 16383 + 63 - lz as u16;
    b[..8].copy_from_slice(&mant.to_le_bytes());
    b[8..].copy_from_slice(&(exp | if neg { 0x8000 } else { 0 }).to_le_bytes());
    b
}

/// Push `v`; a valid register at the new top is a stack overflow (IE|SF, C1 = 1) and the
/// real indefinite is loaded instead.
#[inline]
fn push(c: &mut CpuState, v: f64) {
    let t = c.x87.top.wrapping_sub(1) & 7;
    set_top(c, t);
    if c.x87.tags >> t & 1 != 0 {
        sw_set(c, sw::C1, sw::C1);
        raise(c, sw::IE | sw::SF);
        c.x87.st[t as usize] = INDEFINITE;
    } else {
        c.x87.st[t as usize] = v;
        c.x87.tags |= 1 << t;
    }
    shadow_clear(c, t as usize);
}

#[inline]
fn pop(c: &mut CpuState) {
    let t = c.x87.top;
    c.x87.tags &= !(1 << t);
    set_top(c, t + 1);
}

/// FNINIT: control word 0x037F, status word 0, all registers empty, FIP, FDP and FOP zero.
pub fn finit(c: &mut CpuState) {
    // (the registers keep their contents, which FSAVE/FXSAVE still show: their doubles first)
    mmx_sync(c);
    c.x87_cw_sw = 0x037f;
    c.x87.top = 0;
    c.x87.tags = 0;
    c.x87.exact_mask = 0;
    c.x87_fip = 0;
    c.x87_fdp = 0;
    c.x87_fop = 0;
}

// ---------------------------------------------------------------------------------------------
// MMX aliasing (crate::interp::mmx, the JIT's translate/mmx.rs)
//
// MMn is the 64-bit significand of physical register Rn. In "MMX state" every register's
// 80-bit value is kept exactly in `exact_m`/`exact_se` (`exact_mask` bits 0..7 set, the integer
// bits 8..15 clear), with `st[n]` its double as everywhere else (`ext80_to_f64`, so `reg80`
// and FSAVE/FXSAVE/CONTEXT images see the exact value), all tags valid and TOP = 0. An MMX
// read is then `exact_m[n]`; an MMX write sets `exact_m[n]`, the sign/exponent to all ones
// (SDM vol. 1 9.5.1) and the double.
//
// XPERF-MMXLAZY (`Config::mmx_lazy`): generated MMX code writes no double. Each run sets
// `st_stale`'s eight bits instead (once, before or at its first native write), so
// `st[n]` of a kept 80-bit register may be stale until [`mmx_sync`] recomputes it from
// `exact_m`/`exact_se`. Readers: the interpreter's x87 instructions ([`exec`]) and FNINIT
// ([`finit`]) sync first; the JIT's x87 code sends a stale state to the helper (its prologue's
// check); every image (FSAVE/FXSAVE/XSAVE, the CONTEXT forms, the tag word) reads through
// [`reg80`], which takes a stale register's kept value as it is. A set bit on a register that
// keeps no MMX-shaped 80-bit value (an FXRSTOR or a CONTEXT load wrote it since, or the run never
// wrote it) is ignored, and recomputing such a value that is not stale changes nothing (`st[n]`
// is its double: f64_to_ext80 and ext80_to_f64 round-trip every double), so the bits are only
// ever a hint. mmx_sync clears them, and a write of a register's double (`shadow_clear`: the
// image loads among them) clears its own, so x87 code after FXRSTOR takes no helper trip.

/// `exact_mask & 0xffff` in MMX state (the check generated code makes before its first MMX
/// instruction in a run, with TOP = 0; it sets the tags itself).
pub const MMX_EXACT: u32 = 0xff;

/// Enter MMX state (any MMX instruction but EMMS, before it runs): TOP = 0, all tags valid,
/// every register's 80-bit value kept exactly. Nothing changes when already there.
pub fn mmx_enter(c: &mut CpuState) {
    if c.x87.exact_mask & 0xffff == MMX_EXACT && c.x87.tags == 0xff && c.x87.top == 0 {
        return;
    }
    for p in 0..8 {
        // A kept value stays exact (every write of the register drops it, so `st[p]` is its
        // double, the invariant `reg80` checks): an 80-bit one as it is, an FILD m64 integer as
        // its exact 80-bit image (the double may be its rounding). Otherwise the double's
        // image. Bit operations only: no host float flags (MXCSR's while generated code runs).
        let m = c.x87.exact_mask;
        if m >> 8 >> p & 1 != 0 {
            let raw = i64_to_ext80(c.x87.exact_m[p] as i64);
            shadow_set(c, p, raw);
        } else if m >> p & 1 == 0 {
            let raw = f64_to_ext80(c.x87.st[p]);
            shadow_set(c, p, raw);
        }
    }
    c.x87.tags = 0xff;
    set_top(c, 0);
}

/// MMn in MMX state.
#[inline]
pub fn mmx_get(c: &CpuState, n: u8) -> u64 {
    c.x87.exact_m[n as usize & 7]
}

/// The double of an MMX-written register (sign and exponent all ones, significand `v`).
#[inline]
pub fn mmx_double(v: u64) -> f64 {
    let mut b = [0xffu8; 10];
    b[..8].copy_from_slice(&v.to_le_bytes());
    ext80_to_f64(&b)
}

/// Physical register `p`'s kept 80-bit value when its double may be stale (`st_stale`): the
/// image any reader takes instead of `st[p]`. Only an MMX-shaped one (sign/exponent all ones,
/// as every MMX write leaves it): a run marks all eight registers, and the one kept value
/// whose double is not its nearest rounding, an FILD m64 integer [`mmx_enter`] keeps (its
/// double rounded by RC), never has that exponent. Pure (signal handlers and other threads'
/// CONTEXT reads call it through [`reg80`]).
#[inline]
fn stale_raw(c: &CpuState, p: usize) -> Option<[u8; 10]> {
    if c.x87.st_stale >> p & 1 == 0 || c.x87.exact_mask >> p & 1 == 0 || c.x87.exact_se[p] != 0xffff
    {
        return None;
    }
    let mut b = [0u8; 10];
    b[..8].copy_from_slice(&c.x87.exact_m[p].to_le_bytes());
    b[8..].copy_from_slice(&c.x87.exact_se[p].to_le_bytes());
    Some(b)
}

/// XPERF-MMXLAZY: the doubles of the registers generated MMX code left stale, recomputed from
/// their kept values (as [`mmx_set`] writes them), and `st_stale` cleared. One load when
/// nothing is stale. No allocation, no lock.
#[inline]
pub fn mmx_sync(c: &mut CpuState) {
    if c.x87.st_stale != 0 {
        mmx_sync_stale(c);
    }
}

#[cold]
fn mmx_sync_stale(c: &mut CpuState) {
    for p in 0..8 {
        if let Some(raw) = stale_raw(c, p) {
            c.x87.st[p] = ext80_to_f64(&raw);
        }
    }
    c.x87.st_stale = 0;
}

/// Write MMn in MMX state.
#[inline]
pub fn mmx_set(c: &mut CpuState, n: u8, v: u64) {
    let p = n as usize & 7;
    c.x87.exact_m[p] = v;
    c.x87.exact_se[p] = 0xffff;
    c.x87.exact_mask = (c.x87.exact_mask & !(0x100 << p)) | 1 << p;
    c.x87.st[p] = mmx_double(v);
}

/// EMMS / FEMMS: every register empty (TOP and contents unchanged).
pub fn emms(c: &mut CpuState) {
    c.x87.tags = 0;
}

// ---------------------------------------------------------------------------------------------
// Floating point helpers

#[inline]
fn is_snan(x: f64) -> bool {
    x.is_nan() && x.to_bits() & QUIET == 0
}

#[inline]
fn quiet(x: f64) -> f64 {
    f64::from_bits(x.to_bits() | QUIET)
}

/// m32 bits to double, keeping signalling NaNs signalling (a host conversion would quiet them).
fn f32_bits_to_f64(b: u32) -> f64 {
    let f = f32::from_bits(b);
    if f.is_nan() {
        let s = (b as u64 >> 31) << 63;
        f64::from_bits(s | 0x7ff0_0000_0000_0000 | ((b as u64 & 0x7f_ffff) << 29))
    } else {
        f as f64
    }
}

#[inline]
fn f32_bits_denormal(b: u32) -> bool {
    b & 0x7f80_0000 == 0 && b & 0x7f_ffff != 0
}

#[inline]
fn f64_denormal(x: f64) -> bool {
    x.is_subnormal()
}

/// NaN operand rule (SDM vol. 1 table 4-7): an SNaN raises IE; the result is the NaN operand,
/// quieted: of an SNaN and a QNaN the QNaN, of two SNaNs or two QNaNs the one with the larger
/// significand (Rosetta agrees, tests/x87_special.rs; before 2026-10-21 the larger significand
/// won in the mixed case too).
fn nan_op(c: &mut CpuState, a: f64, b: f64) -> f64 {
    if is_snan(a) || is_snan(b) {
        raise(c, sw::IE);
    }
    let r = match (a.is_nan(), b.is_nan()) {
        (true, true) if is_snan(a) != is_snan(b) => {
            if is_snan(a) {
                b
            } else {
                a
            }
        }
        (true, true) => {
            let (fa, fb) = (a.to_bits() & (FRAC & !QUIET), b.to_bits() & (FRAC & !QUIET));
            if fb > fa { b } else { a }
        }
        (true, false) => a,
        _ => b,
    };
    quiet(r)
}

// ---------------------------------------------------------------------------------------------
// Exact values (crate::x87::f80)

/// The precision control in significand bits: 00 = 24, 10 = 53, 11 (and the reserved 01,
/// as 11) = 64.
#[inline]
fn pc_bits(c: &CpuState) -> u32 {
    match (cw(c) >> 8) & 3 {
        0 => 24,
        2 => 53,
        _ => 64,
    }
}

/// Physical register `p`'s exact value (the value kept for it, else its double) and whether
/// it is encoded as an extended denormal (DE as an arithmetic operand).
fn reg_val(c: &CpuState, p: usize) -> (Val, bool) {
    if c.x87.exact_mask & (0x101 << p) == 0 {
        return (f80::from_f64(c.x87.st[p]), false);
    }
    f80::from_raw(&reg80(c, p))
}

/// ST(i) exactly; an empty register is a stack underflow (IE|SF, C1 = 0) and reads as the
/// real indefinite, as [`st`].
fn st80(c: &mut CpuState, i: u32) -> (Val, bool) {
    let p = phys(c, i);
    if c.x87.tags >> p & 1 != 0 {
        reg_val(c, p)
    } else {
        sw_set(c, sw::C1, 0);
        raise(c, sw::IE | sw::SF);
        (f80::INDEF, false)
    }
}

/// Physical register `p` := the 80-bit value `raw` (valid): its double, and the exact value
/// kept when the double does not represent it (as FLD m80).
fn set_raw(c: &mut CpuState, p: usize, raw: &[u8; 10]) {
    let x = ext80_to_f64(raw);
    c.x87.st[p] = x;
    c.x87.tags |= 1 << p;
    shadow_clear(c, p);
    if must_keep(x, raw) {
        shadow_set(c, p, *raw);
    }
}

/// Keep `raw` beside its double `x`: the double is not its value, or it is a signalling NaN
/// (kept, generated code sends the register's arithmetic and compares to the helper instead
/// of feeding it to FMAX/FCMP, which would raise the host's IOC: MXCSR.IE while generated
/// code runs).
fn must_keep(x: f64, raw: &[u8; 10]) -> bool {
    f64_to_ext80(x) != *raw || (x.is_nan() && x.to_bits() & 1 << 51 == 0)
}

/// ST(i) := `v`.
fn set_st80(c: &mut CpuState, i: u32, v: Val) {
    let p = phys(c, i);
    set_raw(c, p, &f80::to_raw(v));
}

/// Push the 80-bit value `raw` (a full stack loads the indefinite, as [`push`]).
fn push_raw(c: &mut CpuState, raw: &[u8; 10]) {
    let t = (c.x87.top.wrapping_sub(1) & 7) as usize;
    let full = c.x87.tags >> t & 1 != 0;
    push(c, ext80_to_f64(raw));
    if !full {
        set_raw(c, t, raw);
    }
}

/// [`nan_op`] for exact values: an SNaN raises IE; the result is the NaN operand, quieted (of
/// an SNaN and a QNaN the QNaN, of two of a kind the larger significand below the quiet bit,
/// `a` on a tie). An unsupported encoding is invalid: IE and the indefinite.
fn nan_op80(c: &mut CpuState, a: Val, b: Val) -> Val {
    if a.is_snan() || b.is_snan() {
        raise(c, sw::IE);
    }
    if a == Val::Bad || b == Val::Bad {
        return f80::INDEF;
    }
    let r = match (a, b) {
        (Val::Nan { m: ma, .. }, Val::Nan { m: mb, .. }) => {
            if a.is_snan() != b.is_snan() {
                if a.is_snan() { b } else { a }
            } else if mb & (f80::QBIT - 1) > ma & (f80::QBIT - 1) {
                b
            } else {
                a
            }
        }
        (Val::Nan { .. }, _) => a,
        _ => b,
    };
    match r {
        Val::Nan { neg, m } => Val::Nan {
            neg,
            m: m | f80::QBIT,
        },
        v => v,
    }
}

/// PE, UE (tiny and inexact; unmasked, any tiny result), OE and C1 (rounded up in
/// magnitude) of a rounding.
fn flags_of(c: &mut CpuState, r: &f80::Rnd) {
    let mut e = 0;
    if r.ovf {
        e |= sw::OE | sw::PE;
    } else if r.inexact {
        e |= sw::PE;
        if r.tiny {
            e |= sw::UE;
        }
    } else if r.tiny && unmasked(c, sw::UE) {
        e |= sw::UE;
    }
    sw_set(c, sw::C1, if r.up { sw::C1 } else { 0 });
    if e != 0 {
        raise(c, e);
    }
}

/// An exact result rounded to the precision control's width by the rounding control, in
/// the extended exponent range; an invalid operation gives the indefinite (IE), a division
/// of a finite nonzero value by zero the infinity (ZE).
fn finish(c: &mut CpuState, r: f80::Res) -> Val {
    match r {
        f80::Res::Exact(v) => v,
        f80::Res::Invalid => {
            raise(c, sw::IE);
            f80::INDEF
        }
        f80::Res::DivZero(neg) => {
            raise(c, sw::ZE);
            Val::Inf(neg)
        }
        f80::Res::Num {
            neg,
            e,
            sig,
            sticky,
        } => {
            let f = f80::ext(pc_bits(c));
            let r = f80::round(neg, e, sig, sticky, f, rc(c));
            if (r.ovf && unmasked(c, sw::OE)) || (r.tiny && unmasked(c, sw::UE)) {
                return scaled(c, r.ovf, (neg, e, sig, sticky), f);
            }
            flags_of(c, &r);
            r.v
        }
    }
}

/// The unmasked overflow or underflow response for a register destination (SDM vol. 1 8.5.4 and
/// 8.5.5; measured, hw-mf-amd-epyc.txt): the exact result with its exponent biased by 24576 (down
/// for an overflow, up for an underflow), rounded by the precision and rounding controls, with OE
/// or UE, PE when that rounding is inexact and C1 when it rounded up. `num` is the exact result as
/// [`f80::Res::Num`] holds it.
fn scaled(c: &mut CpuState, ovf: bool, num: (bool, i32, u128, bool), f: f80::Fmt) -> Val {
    let (neg, e, sig, sticky) = num;
    let bias = if ovf { -24576 } else { 24576 };
    let r = f80::round(neg, e.wrapping_add(bias), sig, sticky, f, rc(c));
    let mut flags = if ovf { sw::OE } else { sw::UE };
    if r.inexact {
        flags |= sw::PE;
    }
    sw_set(c, sw::C1, if r.up { sw::C1 } else { 0 });
    raise(c, flags);
    r.v
}

/// Two-operand arithmetic; `kind` is the modrm reg field of the D8 form: 0 add, 1 mul,
/// 4 a-b, 5 b-a, 6 a/b, 7 b/a. `den`: an operand is denormal in its format (DE, unless a
/// NaN is involved: Rosetta agrees).
fn arith(c: &mut CpuState, kind: u8, a: Val, b: Val, den: bool) -> Val {
    sw_set(c, sw::C1, 0);
    if a.is_nan() || b.is_nan() {
        return nan_op80(c, a, b);
    }
    if den {
        raise(c, sw::DE);
    }
    let (x, y) = match kind {
        5 | 7 => (b, a),
        _ => (a, b),
    };
    let rcm = rc(c);
    let r = match kind {
        0 => f80::add(x, y, rcm),
        4 | 5 => f80::add(x, y.negate(), rcm),
        1 => f80::mul(x, y),
        _ => f80::div(x, y),
    };
    finish(c, r)
}

fn sqrt(c: &mut CpuState, a: Val, den: bool) -> Val {
    sw_set(c, sw::C1, 0);
    if a.is_nan() {
        return nan_op80(c, a, a);
    }
    if den {
        raise(c, sw::DE);
    }
    finish(c, f80::sqrt(a))
}

/// DE for a compare with a denormal operand (none when a NaN is involved).
fn compare_de(c: &mut CpuState, a: Val, b: Val, den: bool) {
    if den && !a.is_nan() && !b.is_nan() {
        raise(c, sw::DE);
    }
}

/// Compare `a` with `b` into C3/C2/C0 (C1 cleared). `quiet`: unordered compare (only SNaNs
/// raise IE). Returns the C3/C2/C0 code.
fn compare(c: &mut CpuState, a: Val, b: Val, quiet_cmp: bool) -> u16 {
    let r = if a.is_nan() || b.is_nan() {
        if !quiet_cmp || a.is_snan() || b.is_snan() {
            raise(c, sw::IE);
        }
        CMP_UN
    } else {
        match f80::cmp(a, b) {
            1 => CMP_GT,
            -1 => CMP_LT,
            _ => CMP_EQ,
        }
    };
    sw_set(c, sw::CC, r);
    r
}

/// FCOMI/FUCOMI: ZF/PF/CF from the comparison (OF/SF/AF cleared).
fn compare_eflags(c: &mut CpuState, a: Val, b: Val, quiet_cmp: bool) {
    // C1 cleared, C0/C2/C3 unchanged (SDM FCOMI; Rosetta agrees, tests/x87_exact.rs)
    let keep = get_sw(c) & (sw::C0 | sw::C2 | sw::C3);
    let r = compare(c, a, b, quiet_cmp);
    sw_set(c, sw::CC, keep);
    let f = match r {
        CMP_GT => 0,
        CMP_LT => fl::CF,
        CMP_EQ => fl::ZF,
        _ => fl::ZF | fl::PF | fl::CF,
    };
    c.flags.set_bits(fl::ARITH, f);
}

/// FIST/FISTP/FISTTP of `x` as a `bits`-bit integer rounded by `rcm`: out of range, an
/// infinity or a NaN gives the integer indefinite with IE; PE and C1 (rounded up) otherwise.
fn to_int80(c: &mut CpuState, x: Val, rcm: u16, bits: u32) -> u64 {
    sw_set(c, sw::C1, 0);
    match f80::to_int(x, rcm, bits) {
        Some((v, inexact, up)) => {
            if inexact {
                if up {
                    sw_set(c, sw::C1, sw::C1);
                }
                raise(c, sw::PE);
            }
            v
        }
        None => {
            raise(c, sw::IE);
            1u64 << (bits - 1)
        }
    }
}

/// FST m32 / m64 of an exact value the double does not represent: rounded by RC to the
/// format (PE/UE/OE, C1); NaNs keep their payload's upper bits (SNaNs quieted, IE).
fn store_narrow(c: &mut CpuState, v: Val, f: f80::Fmt) -> u64 {
    sw_set(c, sw::C1, 0);
    let (fb, ones) = if f.p == 53 {
        (52, 0x7ffu64 << 52)
    } else {
        (23, 0xffu64 << 23)
    };
    let sign_at = if f.p == 53 { 63 } else { 31 };
    match v {
        Val::Nan { neg, m } => {
            if m & f80::QBIT == 0 {
                raise(c, sw::IE);
            }
            let frac = ((m | f80::QBIT) << 1) >> (64 - fb);
            (neg as u64) << sign_at | ones | frac
        }
        Val::Bad => {
            raise(c, sw::IE);
            1u64 << sign_at | ones | 1 << (fb - 1)
        }
        _ => {
            let r = f80::round_val(v, f, rc(c));
            flags_of(c, &r);
            f80::to_ieee(r.v, f)
        }
    }
}

/// The value ST(0) holds exactly when its double does not represent it (a value kept for
/// it); None otherwise (and for an empty register).
fn kept_st0(c: &CpuState) -> Option<Val> {
    let p = phys(c, 0);
    if c.x87.tags >> p & 1 == 0 || c.x87.exact_mask & (0x101 << p) == 0 {
        return None;
    }
    shadow_of_st0(c).map(|b| f80::from_raw(&b).0)
}

/// Round to an integral value with the control word's rounding control.
#[inline]
fn round_rc(x: f64, rc: u16) -> f64 {
    match rc & 3 {
        0 => x.round_ties_even(),
        1 => x.floor(),
        2 => x.ceil(),
        _ => x.trunc(),
    }
}

#[inline]
fn rc(c: &CpuState) -> u16 {
    (cw(c) >> 10) & 3
}

/// `m * 2^e` as a double (sign `neg`), rounded to nearest-even once.
fn compose(neg: bool, m: u64, e: i64) -> f64 {
    let sign = if neg { SIGN } else { 0 };
    if m == 0 {
        return f64::from_bits(sign);
    }
    let lz = m.leading_zeros();
    let mm = m << lz;
    // Exponent of the top bit.
    let top = e.saturating_add(63 - lz as i64);
    if top > 1023 {
        return f64::from_bits(sign | 0x7ff0_0000_0000_0000);
    }
    if top >= -1022 {
        let r = shr_round(mm, 11);
        f64::from_bits(sign | ((((top + 1023) as u64) << 52) + (r - (1 << 52))))
    } else {
        let s = (11 + (-1022 - top)).min(200) as u32;
        f64::from_bits(sign | shr_round(mm, s))
    }
}

/// `x * 2^k` with a single rounding.
fn ldexp(x: f64, k: i64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let (m, e) = decompose(x);
    compose(x < 0.0, m, e.saturating_add(k))
}

/// next representable f32 toward +inf / -inf.
fn f32_step(f: f32, up: bool) -> f32 {
    if up { f.next_up() } else { f.next_down() }
}

/// FST m32: round `x` with the rounding control; returns the m32 bits.
fn to_f32_bits(c: &mut CpuState, x: f64) -> u32 {
    sw_set(c, sw::C1, 0);
    if x.is_nan() {
        if is_snan(x) {
            raise(c, sw::IE);
        }
        let b = x.to_bits();
        return ((b >> 32) as u32 & 0x8000_0000) | 0x7fc0_0000 | ((b >> 29) as u32 & 0x3f_ffff);
    }
    if x.is_infinite() {
        return (x as f32).to_bits();
    }
    let rcm = rc(c);
    let round = |x: f64| {
        let mut f = x as f32;
        let back = f as f64;
        match rcm {
            1 if back > x => f = f32_step(f, false),
            2 if back < x => f = f32_step(f, true),
            3 if back.abs() > x.abs() => f = f32_step(f, back < 0.0),
            _ => {}
        }
        f
    };
    let f = round(x);
    let back = x as f32 as f64;
    if f as f64 != x || back != x {
        let mut e = sw::PE;
        // overflow: the result rounded with an unbounded exponent exceeds the largest float
        // (rounding x/2 keeps the significand's rounding); a value just above f32::MAX that
        // rounds down to it does not overflow (Rosetta)
        if f.is_infinite() || (round(x / 2.0) as f64 * 2.0).abs() > f32::MAX as f64 {
            e |= sw::OE;
        } else if f.abs() < f32::MIN_POSITIVE {
            e |= sw::UE;
        }
        if (f as f64).abs() > x.abs() {
            sw_set(c, sw::C1, sw::C1);
        }
        raise(c, e);
    } else if x != 0.0 && f.abs() < f32::MIN_POSITIVE && unmasked(c, sw::UE) {
        // an exact tiny result: underflow only when unmasked
        raise(c, sw::UE);
    }
    f.to_bits()
}

/// FST m64 / FST ST(i) source: SNaNs raise IE and are stored quieted; a denormal double (an
/// exact tiny m64 result) raises UE when it is unmasked.
fn store_f64(c: &mut CpuState, x: f64) -> f64 {
    sw_set(c, sw::C1, 0);
    if is_snan(x) {
        raise(c, sw::IE);
        return quiet(x);
    }
    if x.is_subnormal() && unmasked(c, sw::UE) {
        raise(c, sw::UE);
    }
    x
}

/// Memory float/integer operand of a D8/DA/DC/DE arithmetic form, as a double.
unsafe fn mem_operand(c: &mut CpuState, esc: u16, addr: u64, de: bool) -> f64 {
    // SAFETY: the x87 memory operand at `addr`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match esc {
            0 => {
                let b = mem::read(addr, 4) as u32;
                if de && f32_bits_denormal(b) {
                    raise(c, sw::DE);
                }
                f32_bits_to_f64(b)
            }
            2 => mem::read(addr, 4) as u32 as i32 as f64,
            4 => {
                let x = f64::from_bits(mem::read(addr, 8));
                if de && f64_denormal(x) {
                    raise(c, sw::DE);
                }
                x
            }
            _ => mem::read(addr, 2) as u16 as i16 as f64,
        }
    }
}

/// Memory float/integer operand of a D8/DA/DC/DE arithmetic or compare form, exactly, and
/// whether it is a denormal in its format (the caller raises DE).
unsafe fn mem_val(esc: u16, addr: u64) -> (Val, bool) {
    // SAFETY: the x87 memory operand at `addr`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match esc {
            0 => {
                let b = mem::read(addr, 4) as u32;
                (f80::from_f32_bits(b), f32_bits_denormal(b))
            }
            2 => (
                f80::from_i64(mem::read(addr, 4) as u32 as i32 as i64),
                false,
            ),
            4 => {
                let x = f64::from_bits(mem::read(addr, 8));
                (f80::from_f64(x), f64_denormal(x))
            }
            _ => (
                f80::from_i64(mem::read(addr, 2) as u16 as i16 as i64),
                false,
            ),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 80-bit conversions

/// Round `m >> s` to nearest-even (`s` may exceed 63).
fn shr_round(m: u64, s: u32) -> u64 {
    if s == 0 {
        return m;
    }
    if s > 64 {
        return 0;
    }
    let w = (m as u128) << 64 >> s;
    let q = (w >> 64) as u64;
    let rem = w as u64;
    let half = 1u64 << 63;
    if rem > half || (rem == half && q & 1 != 0) {
        q + 1
    } else {
        q
    }
}

/// Double to 80-bit extended (exact).
pub fn f64_to_ext80(x: f64) -> [u8; 10] {
    let b = x.to_bits();
    let sign = ((b >> 63) as u16) << 15;
    let e = ((b >> 52) & 0x7ff) as u16;
    let f = b & FRAC;
    let (exp, mant): (u16, u64) = if e == 0x7ff {
        (0x7fff, 1 << 63 | f << 11)
    } else if e == 0 {
        if f == 0 {
            (0, 0)
        } else {
            let lz = f.leading_zeros();
            // value = f * 2^-1074; the top bit of f is bit (63 - lz).
            let unbiased = 63 - lz as i32 - 1074;
            ((unbiased + 16383) as u16, f << lz)
        }
    } else {
        (e + 16383 - 1023, 1 << 63 | f << 11)
    };
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&mant.to_le_bytes());
    out[8..].copy_from_slice(&(sign | exp).to_le_bytes());
    out
}

/// 80-bit extended to double, rounded to nearest-even. Unsupported encodings (pseudo-NaN,
/// pseudo-infinity, unnormals) give the real indefinite.
pub fn ext80_to_f64(b: &[u8; 10]) -> f64 {
    let mut m8 = [0u8; 8];
    m8.copy_from_slice(&b[..8]);
    let m = u64::from_le_bytes(m8);
    let se = u16::from_le_bytes([b[8], b[9]]);
    let sign = ((se >> 15) as u64) << 63;
    let e = (se & 0x7fff) as i32;
    if e == 0x7fff {
        if m >> 63 == 0 {
            return INDEFINITE;
        }
        let f = (m << 1) >> 12;
        if m << 1 == 0 {
            return f64::from_bits(sign | 0x7ff0_0000_0000_0000);
        }
        // NaN: keep the top 52 fraction bits (an SNaN whose payload sits only in the low bits
        // keeps a nonzero payload).
        let f = if f == 0 { 1 } else { f };
        return f64::from_bits(sign | 0x7ff0_0000_0000_0000 | f);
    }
    if m == 0 {
        return f64::from_bits(sign);
    }
    if e != 0 && m >> 63 == 0 {
        return INDEFINITE;
    }
    // value = m * 2^(e' - 16383 - 63), e' = max(e, 1) (denormals use exponent 1).
    compose(sign != 0, m, e.max(1) as i64 - 16383 - 63)
}

// ---------------------------------------------------------------------------------------------
// Environment / save images

/// Full 2-bit tag of physical register `p`: 00 valid, 01 zero, 10 special, 11 empty.
fn full_tag(c: &CpuState, p: usize) -> u16 {
    if c.x87.tags >> p & 1 == 0 {
        3
    } else {
        // from the 80-bit value (a kept exact one too: FLD m80 of 2^-16011 is valid, not the
        // zero its double is; exec_fuzz): zero 01, special 10 (NaN,
        // infinity, denormal, pseudo-denormal, unnormal), else valid 00
        let r = reg80(c, p);
        let e = u16::from_le_bytes([r[8], r[9]]) & 0x7fff;
        let m = u64::from_le_bytes(r[..8].try_into().unwrap_or([0; 8]));
        if e == 0 && m == 0 {
            1
        } else if e == 0x7fff || e == 0 || m >> 63 == 0 {
            2
        } else {
            0
        }
    }
}

fn full_tag_word(c: &CpuState) -> u16 {
    (0..8).fold(0, |w, p| w | full_tag(c, p) << (2 * p))
}

/// The 28-byte protected-mode environment (FNSTENV, first part of FNSAVE). The reserved upper
/// halves are written as zero (as Rosetta does). With `CpuState::fpx` on: FIP at 12, FCS and FOP
/// (bits 16..26) at 16, FDP at 20, FDS at 24 (layout measured, hw-mf-amd-epyc.txt); without it they
/// are zero.
fn env_image(c: &CpuState, out: &mut [u8]) {
    out[..28].fill(0);
    out[0..2].copy_from_slice(&cw(c).to_le_bytes());
    out[4..6].copy_from_slice(&get_sw(c).to_le_bytes());
    out[8..10].copy_from_slice(&full_tag_word(c).to_le_bytes());
    if c.fpx != 0 {
        let (fcs, fds) = selectors(c);
        let fop = (c.x87_fop as u32 & 0x7ff) << 16;
        out[12..16].copy_from_slice(&(c.x87_fip as u32).to_le_bytes());
        out[16..20].copy_from_slice(&(fcs as u32 | fop).to_le_bytes());
        out[20..24].copy_from_slice(&(c.x87_fdp as u32).to_le_bytes());
        out[24..26].copy_from_slice(&fds.to_le_bytes());
    }
}

/// FCS and FDS as the save images hold them: the code selector of the thread's mode (0x23
/// for 32-bit code, 0x33 for 64-bit code) and Windows' data selector 0x2B (Windows not
/// measured; Linux shows 0x33 and 0 in 64-bit code). Both 0 while no exception has recorded
/// FIP, FDP and FOP since FNINIT (all three 0): the images of code that raises nothing are then
/// those of the switch off and of Rosetta (tests/x87.rs's FLDENV snippet, exec_fuzz's
/// env16_images), as on Intel cores that deprecate FCS and FDS.
fn selectors(c: &CpuState) -> (u16, u16) {
    if c.x87_fip == 0 && c.x87_fdp == 0 && c.x87_fop == 0 {
        return (0, 0);
    }
    let cs = if c.bits32 == 1 {
        crate::decode::SEL_CS as u16
    } else {
        0x33
    };
    (cs, crate::decode::SEL_DS as u16)
}

/// FLDENV's image (the 32-bit layout); with `CpuState::fpx` on also FIP, FDP and FOP, and ES
/// and B as the loaded flags and masks make them (measured, hw-mf-amd-epyc.txt).
fn load_env(c: &mut CpuState, img: &[u8]) {
    let h = |o: usize| u16::from_le_bytes([img[o], img[o + 1]]);
    let (cwv, swv, tw) = (h(0), h(4), h(8));
    c.x87_cw_sw = cwv as u32 | (swv as u32) << 16;
    c.x87.top = ((swv >> 11) & 7) as u32;
    c.x87.tags = (0..8).fold(0, |t, p| {
        if (tw >> (2 * p)) & 3 != 3 {
            t | 1 << p
        } else {
            t
        }
    });
    if c.fpx != 0 {
        let w = |o: usize| u32::from_le_bytes([img[o], img[o + 1], img[o + 2], img[o + 3]]);
        c.x87_fip = w(12) as u64;
        c.x87_fop = (w(16) >> 16) as u16 & 0x7ff;
        c.x87_fdp = w(20) as u64;
        c.x87_cw_sw = crate::fpx::x87_es(c.x87_cw_sw);
    }
}

/// FNSAVE / FLOATING_SAVE_AREA image: the 28-byte environment (32-bit fields: ControlWord,
/// StatusWord, TagWord, ErrorOffset, ErrorSelector, DataOffset, DataSelector), then
/// ST(0)..ST(7) as 80-bit values in stack order.
pub fn fsave_image(c: &CpuState) -> [u8; 108] {
    let mut out = [0u8; 108];
    env_image(c, &mut out[..28]);
    for i in 0..8 {
        let r = reg_image(c, phys(c, i));
        out[28 + 10 * i as usize..38 + 10 * i as usize].copy_from_slice(&r);
    }
    out
}

/// Physical register `p` for a register image (stale contents of empty registers too, as
/// FSAVE/FXSAVE store them).
fn reg_image(c: &CpuState, p: usize) -> [u8; 10] {
    reg80(c, p)
}

/// An FNSAVE image with only the environment filled (the registers are the caller's).
pub fn fsave_image_env(c: &CpuState) -> [u8; 108] {
    let mut out = [0u8; 108];
    env_image(c, &mut out[..28]);
    out
}

/// Load an FNSAVE / FLOATING_SAVE_AREA image (FRSTOR).
pub fn load_fsave_image(c: &mut CpuState, img: &[u8; 108]) {
    load_env(c, &img[..28]);
    for i in 0..8 {
        let mut r = [0u8; 10];
        r.copy_from_slice(&img[28 + 10 * i..38 + 10 * i]);
        let p = phys(c, i as u32);
        load_reg_image(c, p, &r);
    }
}

fn load_reg_image(c: &mut CpuState, p: usize, r: &[u8; 10]) {
    load_reg80(c, p, r);
}

/// Physical register `p` from an 80-bit image (FRSTOR/FXRSTOR), keeping it exact.
fn load_reg80(c: &mut CpuState, p: usize, r: &[u8; 10]) {
    if *r == [0; 10] {
        // +0.0 (and what empty registers usually hold): exact as a double
        c.x87.st[p] = 0.0;
        shadow_clear(c, p);
        return;
    }
    let x = ext80_to_f64(r);
    c.x87.st[p] = x;
    shadow_clear(c, p);
    if must_keep(x, r) {
        shadow_set(c, p, *r);
    }
}

/// Physical register `p` as 80 bits (FSAVE/FXSAVE): the exact value while it is kept.
fn reg80(c: &CpuState, p: usize) -> [u8; 10] {
    if let Some(b) = stale_raw(c, p) {
        return b;
    }
    let x = c.x87.st[p];
    match shadow_raw(c, p) {
        Some(b) if ext80_to_f64(&b).to_bits() == x.to_bits() => b,
        _ => f64_to_ext80(x),
    }
}

/// FXSAVE image (512 bytes): FCW, FSW, abridged FTW, FOP, FIP/FCS, FDP/FDS, MXCSR, MXCSR_MASK
/// (0xFFFF), ST(0)..ST(7) in 16-byte slots, then XMM0..XMM(`xmm_regs`-1) (8 for the 32-bit
/// layout, 16 for the 64-bit one). FOP, FIP and FDP are zero without `CpuState::fpx`; with it
/// they are in the 64-bit form (FXSAVE64) for 16 registers, the 32-bit one for 8
/// ([`fx_pointers_into`]).
pub fn fxsave_image(c: &CpuState, xmm_regs: usize) -> [u8; 512] {
    let mut out = [0u8; 512];
    fxsave_into(c, xmm_regs, &mut out);
    out
}

/// [`fxsave_image`] into `out` (every byte written; the WoW64 system-call path fills the
/// CONTEXT in place).
pub fn fxsave_into(c: &CpuState, xmm_regs: usize, out: &mut [u8; 512]) {
    let head = (cw(c) as u64) | (get_sw(c) as u64) << 16 | (c.x87.tags as u8 as u64) << 32;
    out[0..8].copy_from_slice(&head.to_le_bytes());
    out[8..24].fill(0);
    fx_pointers_into(c, out, xmm_regs >= 16);
    out[24..32].copy_from_slice(&((c.mxcsr as u64) | 0xffff << 32).to_le_bytes());
    for i in 0..8u32 {
        let o = 32 + 16 * i as usize;
        let p = phys(c, i);
        // no exact value kept (the usual case): straight from the double
        let r = if c.x87.exact_mask & (0x101 << p) == 0 {
            f64_to_ext80(c.x87.st[p])
        } else {
            reg_image(c, p)
        };
        out[o..o + 10].copy_from_slice(&r);
        out[o + 10..o + 16].fill(0);
    }
    let n = xmm_regs.min(16);
    for r in 0..n {
        let o = 160 + 16 * r;
        let v = c.xmm[r][0] as u128 | (c.xmm[r][1] as u128) << 64;
        out[o..o + 16].copy_from_slice(&v.to_le_bytes());
    }
    out[160 + 16 * n..].fill(0);
}

/// An FXSAVE image's FOP (bytes 6..8), FIP and FDP (8..24) with `CpuState::fpx` on (nothing
/// without it): `wide`, the REX.W form's 64-bit FIP and FDP; otherwise 32-bit offsets with
/// FCS and FDS (layouts measured, hw-mf-amd-epyc.txt).
pub fn fx_pointers_into(c: &CpuState, out: &mut [u8; 512], wide: bool) {
    if c.fpx == 0 {
        return;
    }
    out[6..8].copy_from_slice(&(c.x87_fop & 0x7ff).to_le_bytes());
    if wide {
        out[8..16].copy_from_slice(&c.x87_fip.to_le_bytes());
        out[16..24].copy_from_slice(&c.x87_fdp.to_le_bytes());
    } else {
        let (fcs, fds) = selectors(c);
        out[8..12].copy_from_slice(&(c.x87_fip as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(fcs as u32).to_le_bytes());
        out[16..20].copy_from_slice(&(c.x87_fdp as u32).to_le_bytes());
        out[20..24].copy_from_slice(&(fds as u32).to_le_bytes());
    }
}

/// FOP, FIP and FDP from an FXSAVE image ([`fx_pointers_into`]'s forms), with `CpuState::fpx`
/// on only.
pub fn load_fx_pointers(c: &mut CpuState, img: &[u8; 512], wide: bool) {
    if c.fpx == 0 {
        return;
    }
    let q = |o: usize| u64::from_le_bytes(img[o..o + 8].try_into().unwrap_or([0; 8]));
    c.x87_fop = u16::from_le_bytes([img[6], img[7]]) & 0x7ff;
    (c.x87_fip, c.x87_fdp) = if wide {
        (q(8), q(16))
    } else {
        (q(8) & 0xffff_ffff, q(16) & 0xffff_ffff)
    };
}

/// The protected-mode environment sizes: 28 bytes (32-bit operand size) or 14 (16-bit).
const ENV32: usize = 28;
const ENV16: usize = 14;

/// (environment bytes, register bytes) of an FLDENV/FNSTENV (`esc` 1) or FRSTOR/FNSAVE (`esc`
/// 5) image whose decoded memory size is `size` (14/28 or 94/108).
fn image_sizes(esc: u16, size: u8) -> (usize, usize) {
    let short = size == 14 || size == 94;
    let env = if short { ENV16 } else { ENV32 };
    (env, if esc == 5 { 80 } else { 0 })
}

/// The 16-bit protected-mode image (FCW, FSW, FTW, FIP, FCS, FDP, FDS: 16 bits each, no FOP;
/// then the registers) from the 32-bit one (FCW, FSW, FTW in 32-bit slots, FIP, FCS and FOP,
/// FDP, FDS; the pointers are zero without `CpuState::fpx`). The result keeps the 32-bit
/// buffer's size; only its first 14 (+ 80) bytes are meaningful.
fn env32_to_16(b: &[u8; 108]) -> [u8; 108] {
    let mut o = [0u8; 108];
    for (to, from) in [(0, 0), (2, 4), (4, 8), (6, 12), (8, 16), (10, 20), (12, 24)] {
        o[to..to + 2].copy_from_slice(&b[from..from + 2]);
    }
    o[ENV16..ENV16 + 80].copy_from_slice(&b[ENV32..ENV32 + 80]);
    o
}

/// The inverse of [`env32_to_16`] (FOP zero).
fn env16_to_32(b: &[u8; 108]) -> [u8; 108] {
    let mut o = [0u8; 108];
    for (from, to) in [(0, 0), (2, 4), (4, 8), (6, 12), (8, 16), (10, 20), (12, 24)] {
        o[to..to + 2].copy_from_slice(&b[from..from + 2]);
    }
    o[ENV32..ENV32 + 80].copy_from_slice(&b[ENV16..ENV16 + 80]);
    o
}

/// The 28-byte FNSTENV environment into `out[..28]`.
pub fn fsave_env_into(c: &CpuState, out: &mut [u8]) {
    env_image(c, out);
}

/// Load an FXSAVE image (FXRSTOR); `xmm_regs` as in [`fxsave_image`].
pub fn load_fxsave_image(c: &mut CpuState, img: &[u8; 512], xmm_regs: usize) {
    let h = |o: usize| u16::from_le_bytes([img[o], img[o + 1]]);
    let (cwv, swv) = (h(0), h(2));
    c.x87_cw_sw = cwv as u32 | (swv as u32) << 16;
    c.x87.top = ((swv >> 11) & 7) as u32;
    c.x87.tags = img[4] as u32;
    if c.fpx != 0 {
        load_fx_pointers(c, img, xmm_regs >= 16);
        c.x87_cw_sw = crate::fpx::x87_es(c.x87_cw_sw);
    }
    c.mxcsr = u32::from_le_bytes([img[24], img[25], img[26], img[27]]);
    for i in 0..8usize {
        let o = 32 + 16 * i;
        let mut r = [0u8; 10];
        r.copy_from_slice(&img[o..o + 10]);
        let p = phys(c, i as u32);
        load_reg_image(c, p, &r);
    }
    for r in 0..xmm_regs.min(16) {
        let o = 160 + 16 * r;
        let v = u128::from_le_bytes(img[o..o + 16].try_into().unwrap());
        c.xmm[r] = [v as u64, (v >> 64) as u64];
    }
}

// ---------------------------------------------------------------------------------------------
// Packed BCD

/// 10^18: FBSTP's exclusive magnitude limit.
const BCD_LIMIT: f64 = 1e18;

fn bcd_to_f64(b: &[u8; 10]) -> f64 {
    let mut v: u64 = 0;
    for k in (0..9).rev() {
        v = v * 100 + (b[k] >> 4) as u64 * 10 + (b[k] & 0xf) as u64;
    }
    let x = v as f64;
    if b[9] & 0x80 != 0 { -x } else { x }
}

/// The packed BCD integer (digits as decimal; invalid digits as bcd_to_f64 reads them).
fn bcd_to_i64(b: &[u8; 10]) -> i64 {
    let mut v: i64 = 0;
    for k in (0..9).rev() {
        v = v * 100 + (b[k] >> 4) as i64 * 10 + (b[k] & 0xf) as i64;
    }
    if b[9] & 0x80 != 0 { -v } else { v }
}

/// FBSTP of an exact (kept) value: rounded by RC to an integer (PE, C1 when rounded up in
/// magnitude), IE and the indefinite beyond 18 digits; `dbl` (the register's double) gives a
/// zero result its sign.
fn val_to_bcd(c: &mut CpuState, v: Val, dbl: f64) -> [u8; 10] {
    const INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];
    sw_set(c, sw::C1, 0);
    let rcm = rc(c);
    let Some((u, inexact, up)) = f80::to_int(v, rcm, 64) else {
        raise(c, sw::IE);
        return INDEFINITE;
    };
    let i = u as i64;
    if i.unsigned_abs() >= 1_000_000_000_000_000_000 {
        raise(c, sw::IE);
        return INDEFINITE;
    }
    if inexact {
        if up {
            sw_set(c, sw::C1, sw::C1);
        }
        raise(c, sw::PE);
    }
    let mut m = i.unsigned_abs();
    let mut out = [0u8; 10];
    for b in out.iter_mut().take(9) {
        let lo = (m % 10) as u8;
        m /= 10;
        let hi = (m % 10) as u8;
        m /= 10;
        *b = hi << 4 | lo;
    }
    if i < 0 || (i == 0 && dbl.is_sign_negative()) {
        out[9] = 0x80;
    }
    out
}

fn f64_to_bcd(c: &mut CpuState, x: f64) -> [u8; 10] {
    sw_set(c, sw::C1, 0);
    let r = round_rc(x, rc(c));
    if x.is_nan() || r.abs() >= BCD_LIMIT {
        raise(c, sw::IE);
        return [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];
    }
    if r != x {
        if r.abs() > x.abs() {
            sw_set(c, sw::C1, sw::C1);
        }
        raise(c, sw::PE);
    }
    let mut v = r.abs() as u64;
    let mut out = [0u8; 10];
    for b in out.iter_mut().take(9) {
        let lo = (v % 10) as u8;
        v /= 10;
        let hi = (v % 10) as u8;
        v /= 10;
        *b = hi << 4 | lo;
    }
    if r.is_sign_negative() {
        out[9] = 0x80;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// FPREM / FPREM1, FXTRACT, FSCALE

/// Split a finite nonzero double into (53-bit integer significand with bit 52 set, exponent
/// of its lowest bit).
fn decompose(x: f64) -> (u64, i64) {
    let b = x.to_bits();
    let e = ((b >> 52) & 0x7ff) as i64;
    let f = b & FRAC;
    if e == 0 {
        let lz = f.leading_zeros() as i64 - 11;
        (f << lz, -1074 - lz)
    } else {
        (f | 1 << 52, e - 1075)
    }
}

/// Partial remainder (FPREM: truncating quotient; FPREM1: round-to-nearest quotient).
fn fprem(c: &mut CpuState, ieee: bool) {
    let a = st(c, 0);
    let b = st(c, 1);
    sw_set(c, sw::CC, 0);
    if a.is_nan() || b.is_nan() {
        let r = nan_op(c, a, b);
        set_st(c, 0, r);
        return;
    }
    if a.is_infinite() || b == 0.0 {
        raise(c, sw::IE);
        set_st(c, 0, INDEFINITE);
        return;
    }
    if b.is_infinite() || a == 0.0 {
        return;
    }
    // Both significands are 53-bit integers with bit 52 set, so the difference of their
    // exponents is the SDM's exponent difference D.
    let (ma, ea) = decompose(a);
    let (mb, eb) = decompose(b);
    let d = ea - eb;
    let neg = a < 0.0;
    if d >= 64 {
        // Partial reduction: reduce the exponent difference by d - n (n in 32..63).
        let n = 32 + (d - 32) % 32;
        let r = (((ma as u128) << n) % mb as u128) as u64;
        set_st(c, 0, compose(neg, r, eb + d - n));
        sw_set(c, sw::C2, sw::C2);
        return;
    }
    // Quotient and remainder in units of 2^min(ea, eb); `den` is |b| in those units.
    let (mut q, r, den, r_exp) = if d >= 0 {
        let num = (ma as u128) << d;
        (
            (num / mb as u128) as u64,
            (num % mb as u128) as u64,
            mb as u128,
            eb,
        )
    } else if d == -1 {
        (0, ma, (mb as u128) << 1, ea)
    } else {
        (0, ma, u128::MAX, ea)
    };
    let (mut rem, mut flip) = (r, false);
    if ieee {
        // Round the quotient to nearest-even: compare 2r with the divisor.
        let two_r = 2 * r as u128;
        if two_r > den || (two_r == den && q & 1 != 0) {
            q += 1;
            rem = (den - r as u128) as u64;
            flip = true;
        }
    }
    set_st(c, 0, compose(neg != flip, rem, r_exp));
    let mut cc = 0;
    if q & 1 != 0 {
        cc |= sw::C1;
    }
    if q & 2 != 0 {
        cc |= sw::C3;
    }
    if q & 4 != 0 {
        cc |= sw::C0;
    }
    sw_set(c, sw::CC, cc);
}

fn fxtract(c: &mut CpuState) {
    sw_set(c, sw::C1, 0);
    // a kept exact value (FLD m80, FILD m64 / FBLD beyond 53 bits): its exponent and its
    // full significand (the double lost bits of it, or its exponent is beyond the double's
    // range; Rosetta extracts both exactly: exec_fuzz)
    let p = phys(c, 0);
    if c.x87.tags >> p & 1 != 0 && c.x87.exact_mask & (0x101 << p) != 0 {
        let raw = reg80(c, p);
        let se = u16::from_le_bytes([raw[8], raw[9]]);
        let e = se & 0x7fff;
        let m = u64::from_le_bytes(raw[..8].try_into().unwrap_or([0; 8]));
        if e != 0 && m >> 63 == 0 {
            // an unsupported encoding (unnormal, pseudo-NaN/infinity): invalid
            raise(c, sw::IE);
            set_st(c, 0, INDEFINITE);
            push(c, INDEFINITE);
            return;
        }
        if e != 0x7fff && m != 0 {
            // normal, or a (pseudo-)denormal normalised (DE)
            let (m, ex) = if e == 0 {
                raise(c, sw::DE);
                let z = m.leading_zeros();
                (m << z, -16382 - z as i32)
            } else {
                (m, e as i32 - 16383)
            };
            set_st(c, 0, ex as f64);
            let mut sig = [0u8; 10];
            sig[..8].copy_from_slice(&m.to_le_bytes());
            sig[8..10].copy_from_slice(&((se & 0x8000) | 0x3fff).to_le_bytes());
            push_raw(c, &sig);
            return;
        }
    }
    let x = st(c, 0);
    let (e, s) = if x.is_nan() {
        let q = nan_op(c, x, x);
        (q, q)
    } else if x.is_infinite() {
        (f64::INFINITY, x)
    } else if x == 0.0 {
        raise(c, sw::ZE);
        (f64::NEG_INFINITY, x)
    } else {
        let (m, e) = decompose(x);
        let sig = f64::from_bits((m & FRAC) | 0x3ff0_0000_0000_0000);
        ((e + 52) as f64, if x < 0.0 { -sig } else { sig })
    };
    set_st(c, 0, e);
    push(c, s);
}

fn fscale(c: &mut CpuState) {
    sw_set(c, sw::C1, 0);
    let x = st(c, 0);
    let y = st(c, 1);
    let r = if x.is_nan() || y.is_nan() {
        nan_op(c, x, y)
    } else if y.is_infinite() {
        if (x == 0.0 && y > 0.0) || (x.is_infinite() && y < 0.0) {
            raise(c, sw::IE);
            INDEFINITE
        } else if y > 0.0 {
            if x == 0.0 { x } else { x * f64::INFINITY }
        } else {
            x * 0.0
        }
    } else if x == 0.0 || x.is_infinite() {
        x
    } else {
        let k = y.trunc().clamp(-1e5, 1e5) as i64;
        let r = ldexp(x, k);
        if r.is_infinite() && unmasked(c, sw::OE) {
            // exact in the extended range: the scaled result beyond it (measured,
            // hw-mf-amd-epyc.txt); beyond the scaled range too, the masked result below with the
            // exception
            if let Val::Fin { neg, e, m } = f80::from_f64(x)
                && e.wrapping_add(k as i32) <= 16383 + 24576
            {
                let e = e.wrapping_add(k as i32);
                let v = if e > 16383 {
                    raise(c, sw::OE);
                    Val::Fin {
                        neg,
                        e: e.wrapping_sub(24576),
                        m,
                    }
                } else {
                    Val::Fin { neg, e, m }
                };
                set_st80(c, 0, v);
                return;
            }
        }
        if r.is_infinite() {
            raise(c, sw::OE | sw::PE);
            sw_set(c, sw::C1, sw::C1);
        }
        r
    };
    set_st(c, 0, r);
}

// ---------------------------------------------------------------------------------------------
// Transcendentals

/// 2^63: FSIN/FCOS/FSINCOS/FPTAN operand limit (C2 = 1, operand unchanged beyond it).
const TRIG_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// Checks a trig operand: Some(result for ST(0)) when the instruction is done (NaN,
/// infinity, out of range); sets C2.
fn trig_check(c: &mut CpuState, x: f64) -> Option<f64> {
    sw_set(c, sw::C1 | sw::C2, 0);
    if x.is_nan() {
        return Some(nan_op(c, x, x));
    }
    if x.is_infinite() {
        raise(c, sw::IE);
        return Some(INDEFINITE);
    }
    if x.abs() >= TRIG_LIMIT {
        sw_set(c, sw::C2, sw::C2);
        return Some(x);
    }
    None
}

/// FSIN/FCOS/FPTAN of a finite `x` below [`TRIG_LIMIT`]: [`trig`]'s in its range (which the
/// JIT computes natively to the same bits), x / 1 / x below it (|x| < 2^-27: the next term is
/// below half an ulp), the host libm above (the JIT's helper; its reduction is exact, the
/// x87's is by pi66: results differ from 2^40 to 2^63).
fn fsin(x: f64) -> f64 {
    if trig::in_range(x) {
        trig::sin(x)
    } else if x.to_bits() >> 52 & 0x7ff < trig::EXP_LO {
        x
    } else {
        x.sin()
    }
}

fn fcos(x: f64) -> f64 {
    if trig::in_range(x) {
        trig::cos(x)
    } else if x.to_bits() >> 52 & 0x7ff < trig::EXP_LO {
        1.0
    } else {
        x.cos()
    }
}

fn fptan(x: f64) -> f64 {
    if trig::in_range(x) {
        trig::tan(x)
    } else if x.to_bits() >> 52 & 0x7ff < trig::EXP_LO {
        x
    } else {
        x.tan()
    }
}

/// Transcendental result: NaN from non-NaN operands is invalid; anything not exactly
/// representable is inexact.
fn trans_result(c: &mut CpuState, r: f64, exact: bool) -> f64 {
    if r.is_nan() {
        raise(c, sw::IE);
        return INDEFINITE;
    }
    if !exact {
        raise(c, sw::PE);
    }
    r
}

/// Binary transcendentals that replace ST(1) and pop (FYL2X, FYL2XP1, FPATAN).
fn trans2(c: &mut CpuState, f: fn(&mut CpuState, f64, f64) -> f64) {
    sw_set(c, sw::C1, 0);
    let x = st(c, 0);
    let y = st(c, 1);
    let r = if x.is_nan() || y.is_nan() {
        nan_op(c, x, y)
    } else {
        f(c, x, y)
    };
    set_st(c, 1, r);
    pop(c);
}

fn fyl2x(c: &mut CpuState, x: f64, y: f64) -> f64 {
    if x == 0.0 && y.is_finite() && y != 0.0 {
        raise(c, sw::ZE);
        return if y > 0.0 {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if x < 0.0 {
        raise(c, sw::IE);
        return INDEFINITE;
    }
    let r = y * x.log2();
    trans_result(c, r, x == 1.0 || (x.log2().fract() == 0.0 && y.is_finite()))
}

/// [`X87_TRANS80`] F2XM1 of a valid finite ST(0) with 2^-900 <= |x| < 1: 2^x - 1 in
/// double-double, rounded to 64 bits by RC (PE, C1 = rounded up); None (nothing changed) for
/// anything else, which the double path computes (zero, +-1, NaNs, out of range, denormal).
fn f2xm1_80(c: &mut CpuState) -> Option<Val> {
    if c.x87.tags >> phys(c, 0) & 1 == 0 {
        return None;
    }
    let (x, den) = reg_val(c, phys(c, 0));
    let Val::Fin { neg, e, m } = x else {
        return None;
    };
    if den || !(-900..0).contains(&e) {
        return None;
    }
    let v = dd::sig(m).mul_f(2f64.powi(e));
    let r = dd::exp2m1(if neg { -v } else { v });
    let rnd = dd::round(r, 0, dd::EXT64, rc(c))?;
    if rnd.tiny || rnd.ovf {
        return None;
    }
    sw_set(c, sw::C1, 0);
    if rnd.inexact {
        raise(c, sw::PE);
        if rnd.up {
            sw_set(c, sw::C1, sw::C1);
        }
    }
    Some(rnd.v)
}

/// [`X87_TRANS80`] FYL2X of valid finite operands, x > 0 and not 1, y nonzero: y log2 x in
/// double-double, rounded to 64 bits by RC into ST(1), then the pop; false (nothing changed)
/// for anything else, which the double path computes.
fn fyl2x_80(c: &mut CpuState) -> bool {
    let (p0, p1) = (phys(c, 0), phys(c, 1));
    if c.x87.tags >> p0 & 1 == 0 || c.x87.tags >> p1 & 1 == 0 {
        return false;
    }
    let ((x, dx), (y, dy)) = (reg_val(c, p0), reg_val(c, p1));
    let (
        Val::Fin {
            neg: false,
            e: ex,
            m: mx,
        },
        Val::Fin {
            neg: yn,
            e: ey,
            m: my,
        },
    ) = (x, y)
    else {
        return false;
    };
    if dx || dy {
        return false;
    }
    let (li, rest) = dd::log2(ex, mx);
    let l = rest + dd::Dd::from(li as f64);
    if l.0 == 0.0 {
        return false;
    }
    let r = l * dd::sig(my);
    let Some(rnd) = dd::round(if yn { -r } else { r }, ey, dd::EXT64, rc(c)) else {
        return false;
    };
    if rnd.tiny || rnd.ovf {
        return false;
    }
    sw_set(c, sw::C1, 0);
    if rnd.inexact {
        raise(c, sw::PE);
        if rnd.up {
            sw_set(c, sw::C1, sw::C1);
        }
    }
    set_st80(c, 1, rnd.v);
    pop(c);
    true
}

fn fyl2xp1(c: &mut CpuState, x: f64, y: f64) -> f64 {
    let r = y * (x.ln_1p() * std::f64::consts::LOG2_E);
    trans_result(c, r, x == 0.0)
}

fn fpatan(c: &mut CpuState, x: f64, y: f64) -> f64 {
    let r = y.atan2(x);
    trans_result(c, r, y == 0.0 && x > 0.0)
}

// ---------------------------------------------------------------------------------------------
// Execution

/// FCMOVcc condition (DA/DB C0..DF): modrm bits 3..4 select B/E/BE/U, DB negates.
fn fcmov_cond(c: &CpuState, esc: u16, modrm: u8) -> bool {
    let k = match (modrm >> 3) & 3 {
        0 => cc::B,
        1 => cc::E,
        2 => cc::BE,
        _ => cc::P,
    };
    c.flags.cond(k) ^ (esc == 3)
}

/// Execute an `Op::X87` instruction.
///
/// # Safety
/// As [`crate::interp::exec`]: memory operands must be mapped host memory.
pub unsafe fn exec(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let Op::X87(code) = i.op else {
        return Err(Fault::InvalidOpcode);
    };
    mmx_sync(c);
    if c.fpx != 0 {
        // SAFETY: this fn's contract is exec_fpx's
        return unsafe { exec_fpx(c, i, code) };
    }
    // SAFETY: this fn's contract is exec_code's
    unsafe { exec_code(c, i, code) }
}

/// [`exec`] with `CpuState::fpx` on (audit D4, [`crate::fpx`]). A waiting instruction (all but
/// FNINIT, FNCLEX, FNSTSW, FNSTCW, FNSTENV, FNSAVE and the 8087 FNENI, FNDISI, FNSETPM) first
/// takes a pending exception: #MF, nothing executed. An instruction that raises a class the
/// control word unmasks then gets the unmasked response, as measured on a CPU (hw-mf-amd-epyc.txt):
/// - invalid (a stack fault too), denormal, zero-divide: the registers, TOP and tags as
///   before; the condition codes and EFLAGS as the instruction set them (FCOM and FCOMI of a
///   NaN), these classes' flags, ES and B. A denormal FLD m32/m64 still loads.
/// - overflow or underflow to memory: no store, no pop, C1 clear, OE or UE without PE.
/// - overflow or underflow to a register: the scaled result ([`scaled`], FSCALE's overflow).
/// - precision: the result, stored and popped.
///
/// FIP, FDP (memory forms) and FOP are recorded when an instruction raises an unmasked
/// exception; a CPU records them at every non-control instruction (the deviation plan D4 12.6
/// keeps). Cost with every class masked: the pending test and the TLS reset.
///
/// # Safety
/// As [`exec`].
unsafe fn exec_fpx(c: &mut CpuState, i: &Inst, code: u16) -> Result<(), Fault> {
    let esc = (code >> 8) & 7;
    let modrm = code as u8;
    let reg = modrm >= 0xc0;
    let r = (modrm >> 3) & 7;
    let waits = if reg {
        !(esc == 3 && r == 4) && !(esc == 7 && r == 4)
    } else {
        !matches!((esc, r), (1, 6) | (5, 6) | (1, 7) | (5, 7))
    };
    if waits && crate::fpx::x87_pending(c.x87_cw_sw) {
        return Err(Fault::X87Fp);
    }
    RAISED.set(0);
    let cw0 = cw(c);
    if !waits || cw0 & 0x3f == 0x3f {
        // SAFETY: this fn's contract is exec_code's
        return unsafe { exec_code(c, i, code) };
    }
    let (keep, sw0) = (c.x87, get_sw(c));
    let at = c.rip.wrapping_sub(i.len as u64);
    let fdp = match i.ops[0] {
        Operand::Mem(ref m) if !reg => Some(ea(c, m)),
        _ => None,
    };
    // SAFETY: this fn's contract is exec_code's
    let res = unsafe { exec_code(c, i, code) };
    let raised = RAISED.get();
    let hit = raised & !cw0 & 0x3f;
    if res.is_err() || hit == 0 {
        return res;
    }
    c.x87_fip = at;
    if let Some(a) = fdp {
        c.x87_fdp = a;
    }
    // SAFETY: the instruction's bytes at `at` were just decoded (this fn's contract)
    c.x87_fop = unsafe { fop_of(at, i.len, code, reg) };
    let fld = !reg && matches!((esc, r), (1, 0) | (5, 0));
    let pre = hit & (sw::IE | sw::DE | sw::ZE) != 0 && !(fld && hit & (sw::IE | sw::ZE) == 0);
    let mem_post =
        !pre && hit & (sw::OE | sw::UE) != 0 && !reg && crate::interp::x87_mem_writes(code);
    if pre || mem_post {
        c.x87 = keep;
        let (flags, cc) = if pre {
            (sw::IE | sw::DE | sw::ZE | sw::SF, sw::CC)
        } else {
            (
                sw::IE | sw::DE | sw::ZE | sw::SF | sw::OE | sw::UE,
                sw::CC & !sw::C1,
            )
        };
        let s = get_sw(c) & cc | sw0 & (sw::TOP | 0x7f) | raised & flags | sw::ES | sw::B;
        put_sw(c, s);
    }
    Ok(())
}

/// FOP of the x87 instruction at `at` (`len` bytes, [`Op::X87`] `code`): the escape byte's low
/// three bits and the ModRM byte. A memory form's ModRM is read from the instruction's bytes
/// (`code` keeps only its reg field); prefixes are never escape bytes.
///
/// # Safety
/// The instruction's `len` bytes at `at` are readable.
unsafe fn fop_of(at: u64, len: u8, code: u16, reg: bool) -> u16 {
    if reg {
        return code & 0x7ff;
    }
    for k in 0..(len as u64).saturating_sub(1) {
        // SAFETY: within the instruction (this fn's contract)
        let b = unsafe { mem::read(at.wrapping_add(k), 1) } as u16;
        if (0xd8..=0xdf).contains(&b) {
            // SAFETY: the ModRM byte follows the escape within the instruction
            let m = unsafe { mem::read(at.wrapping_add(k + 1), 1) } as u16;
            return (b & 7) << 8 | m;
        }
    }
    code & 0x7ff
}

/// [`exec`]'s instruction `code` (the masked responses; see [`exec_fpx`]).
///
/// # Safety
/// As [`exec`].
unsafe fn exec_code(c: &mut CpuState, i: &Inst, code: u16) -> Result<(), Fault> {
    let esc = (code >> 8) & 7;
    let modrm = code as u8;
    if modrm & 0xc0 == 0xc0 {
        exec_reg(c, esc, modrm)
    } else {
        let Operand::Mem(ref m) = i.ops[0] else {
            return Err(Fault::InvalidOpcode);
        };
        let addr = ea(c, m);
        // SAFETY: this fn's contract: the memory operand at `addr` is mapped host memory
        unsafe { exec_mem(c, esc, (modrm >> 3) & 7, addr, i.size) }
    }
}

fn exec_reg(c: &mut CpuState, esc: u16, modrm: u8) -> Result<(), Fault> {
    let r = (modrm >> 3) & 7;
    let n = (modrm & 7) as u32;
    match (esc, r) {
        // D8: ST(0) = ST(0) op ST(i); FCOM/FCOMP.
        (0, 2) | (4, 2) => {
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, n));
            compare_de(c, a, b, da || db);
            compare(c, a, b, false);
        }
        (0, 3) | (4, 3) | (6, 2) => {
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, n));
            compare_de(c, a, b, da || db);
            compare(c, a, b, false);
            pop(c);
        }
        (0, _) => {
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, n));
            let v = arith(c, r, a, b, da || db);
            set_st80(c, 0, v);
        }
        // DC / DE: ST(i) = ST(i) op ST(0) (the reversed forms swap); DE pops.
        (4, _) | (6, _) => {
            if esc == 6 && r == 3 {
                if n != 1 {
                    return Err(Fault::InvalidOpcode);
                }
                // FCOMPP
                let ((a, da), (b, db)) = (st80(c, 0), st80(c, 1));
                compare_de(c, a, b, da || db);
                compare(c, a, b, false);
                pop(c);
                pop(c);
                return Ok(());
            }
            let kind = if r >= 4 { r ^ 1 } else { r };
            let ((a, da), (b, db)) = (st80(c, n), st80(c, 0));
            let v = arith(c, kind, a, b, da || db);
            set_st80(c, n, v);
            if esc == 6 {
                pop(c);
            }
        }
        (1, 0) => {
            // FLD ST(i): the exact value travels
            sw_set(c, sw::C1, 0);
            if is_valid(c, n) {
                let raw = reg80(c, phys(c, n));
                push_raw(c, &raw);
            } else {
                let v = st(c, n);
                push(c, v);
            }
        }
        (1, 1) | (5, 1) | (7, 1) => fxch(c, n),
        (1, 2) => {
            if n != 0 {
                return Err(Fault::InvalidOpcode);
            }
            // FNOP
        }
        (1, 3) | (5, 3) | (7, 2) | (7, 3) => {
            // FSTP ST(i) (D9 D8 / DF D0 / DF D8 are aliases)
            fst_st(c, n);
            pop(c);
        }
        (5, 2) => fst_st(c, n),
        (1, 4) => match n {
            0 | 1 => {
                // FCHS / FABS: sign-bit operations (NaNs are not quieted; a kept value too).
                sw_set(c, sw::C1, 0);
                if is_valid(c, 0) {
                    let p = phys(c, 0);
                    let mut raw = reg80(c, p);
                    if n == 0 {
                        raw[9] ^= 0x80;
                    } else {
                        raw[9] &= 0x7f;
                    }
                    set_raw(c, p, &raw);
                } else {
                    let v = st(c, 0);
                    set_st(c, 0, v);
                }
            }
            4 => {
                // FTST
                let (x, d) = st80(c, 0);
                compare_de(c, x, Val::Zero(false), d);
                compare(c, x, Val::Zero(false), false);
            }
            5 => fxam(c),
            _ => return Err(Fault::InvalidOpcode),
        },
        (1, 5) => {
            // FLD1, FLDL2T, FLDL2E, FLDPI, FLDLG2, FLDLN2, FLDZ: the 64-bit significands, the
            // irrational ones rounded by RC from the next bits (SDM vol. 1 8.3.9; no flag:
            // a later narrowing store raises PE). `up`: the rounded-up value (nearest rounds
            // up for all but log2(10), whose next bits are below half).
            let rcm = rc(c);
            let (se, m, nearest_up): (u16, u64, bool) = match n {
                0 => (0x3fff, 1 << 63, false),
                1 => (0x4000, 0xd49a_784b_cd1b_8afe, false),
                2 => (0x3fff, 0xb8aa_3b29_5c17_f0bb, true),
                3 => (0x4000, 0xc90f_daa2_2168_c234, true),
                4 => (0x3ffd, 0x9a20_9a84_fbcf_f798, true),
                5 => (0x3ffe, 0xb172_17f7_d1cf_79ab, true),
                6 => (0, 0, false),
                _ => return Err(Fault::InvalidOpcode),
            };
            let up = (1..=5).contains(&n) && (rcm == 2 || (rcm == 0 && nearest_up));
            let mut raw = [0u8; 10];
            raw[..8].copy_from_slice(&(m + up as u64).to_le_bytes());
            raw[8..].copy_from_slice(&se.to_le_bytes());
            sw_set(c, sw::C1, 0);
            push_raw(c, &raw);
        }
        (1, 6) => match n {
            0 => {
                // F2XM1
                if X87_TRANS80.load(std::sync::atomic::Ordering::Relaxed)
                    && let Some(v) = f2xm1_80(c)
                {
                    set_st80(c, 0, v);
                    return Ok(());
                }
                sw_set(c, sw::C1, 0);
                let x = st(c, 0);
                let v = if x.is_nan() {
                    nan_op(c, x, x)
                } else {
                    let r = (x * std::f64::consts::LN_2).exp_m1();
                    trans_result(c, r, x == 0.0 || x == 1.0 || x == -1.0)
                };
                set_st(c, 0, v);
            }
            1 => {
                if !(X87_TRANS80.load(std::sync::atomic::Ordering::Relaxed) && fyl2x_80(c)) {
                    trans2(c, fyl2x);
                }
            }
            2 => {
                // FPTAN
                let x = st(c, 0);
                if let Some(v) = trig_check(c, x) {
                    set_st(c, 0, v);
                    if v.is_nan() {
                        // NaN operand / masked invalid: the pushed result is the NaN too.
                        push(c, v);
                    }
                    return Ok(());
                }
                let r = trans_result(c, fptan(x), x == 0.0);
                set_st(c, 0, r);
                push(c, 1.0);
            }
            3 => trans2(c, fpatan),
            4 => fxtract(c),
            5 => fprem(c, true),
            6 => {
                sw_set(c, sw::C1, 0);
                set_top(c, c.x87.top.wrapping_sub(1));
            }
            _ => {
                sw_set(c, sw::C1, 0);
                set_top(c, c.x87.top + 1);
            }
        },
        (1, 7) => match n {
            0 => fprem(c, false),
            1 => trans2(c, fyl2xp1),
            2 => {
                let (x, d) = st80(c, 0);
                let v = sqrt(c, x, d);
                set_st80(c, 0, v);
            }
            3 => {
                // FSINCOS: ST(0) = sin, push cos.
                let x = st(c, 0);
                if let Some(v) = trig_check(c, x) {
                    set_st(c, 0, v);
                    if v.is_nan() {
                        // NaN operand / masked invalid: both results are the NaN.
                        push(c, v);
                    }
                    return Ok(());
                }
                let (s, co) = (fsin(x), fcos(x));
                let s = trans_result(c, s, x == 0.0);
                set_st(c, 0, s);
                push(c, co);
            }
            4 => {
                // FRNDINT
                sw_set(c, sw::C1, 0);
                let (x, d) = st80(c, 0);
                let v = if x.is_nan() {
                    nan_op80(c, x, x)
                } else {
                    if d {
                        raise(c, sw::DE);
                    }
                    let (r, inexact, up) = f80::round_int(x, rc(c));
                    if inexact {
                        if up {
                            sw_set(c, sw::C1, sw::C1);
                        }
                        raise(c, sw::PE);
                    }
                    r
                };
                set_st80(c, 0, v);
            }
            5 => fscale(c),
            6 | 7 => {
                let x = st(c, 0);
                let v = trig_check(c, x).unwrap_or_else(|| {
                    let r = if n == 6 { fsin(x) } else { fcos(x) };
                    trans_result(c, r, x == 0.0)
                });
                set_st(c, 0, v);
            }
            _ => unreachable!(),
        },
        // FCMOVcc
        (2, 0..=3) | (3, 0..=3) => {
            sw_set(c, sw::C1, 0);
            let both = is_valid(c, 0) && is_valid(c, n);
            let a = st(c, 0);
            let v = st(c, n);
            let cond = fcmov_cond(c, esc, modrm);
            if !both {
                // a masked stack underflow: the indefinite where an operand was empty
                set_st(c, 0, if cond { v } else { a });
            } else if cond {
                let raw = reg80(c, phys(c, n));
                set_raw(c, phys(c, 0), &raw);
            }
        }
        (2, 5) => {
            if n != 1 {
                return Err(Fault::InvalidOpcode);
            }
            // FUCOMPP
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, 1));
            compare_de(c, a, b, da || db);
            compare(c, a, b, true);
            pop(c);
            pop(c);
        }
        (3, 4) => match n {
            0 | 1 | 4 => {} // FENI / FDISI / FSETPM: no-ops on 387+
            2 => {
                let s = get_sw(c);
                put_sw(c, s & 0x7f00);
            }
            3 => finit(c),
            _ => return Err(Fault::InvalidOpcode),
        },
        (3, 5) | (3, 6) | (7, 5) | (7, 6) => {
            // FUCOMI / FCOMI (DB), FUCOMIP / FCOMIP (DF)
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, n));
            compare_de(c, a, b, da || db);
            compare_eflags(c, a, b, r == 5);
            if esc == 7 {
                pop(c);
            }
        }
        (5, 0) => {
            // FFREE
            let p = phys(c, n);
            c.x87.tags &= !(1 << p);
        }
        (7, 0) => {
            // FFREEP
            let p = phys(c, n);
            c.x87.tags &= !(1 << p);
            pop(c);
        }
        (5, 4) | (5, 5) => {
            // FUCOM / FUCOMP
            let ((a, da), (b, db)) = (st80(c, 0), st80(c, n));
            compare_de(c, a, b, da || db);
            compare(c, a, b, true);
            if r == 5 {
                pop(c);
            }
        }
        (7, 4) if n == 0 => {
            // FNSTSW AX (normally decoded to Op::Fnstsw)
            let s = get_sw(c) as u64;
            c.gpr[0] = (c.gpr[0] & !0xffff) | s;
        }
        _ => return Err(Fault::InvalidOpcode),
    }
    Ok(())
}

fn fxch(c: &mut CpuState, n: u32) {
    sw_set(c, sw::C1, 0);
    let (p0, pn) = (phys(c, 0), phys(c, n));
    let (s0, sn) = (shadow_raw(c, p0), shadow_raw(c, pn));
    let a = st(c, 0);
    let b = st(c, n);
    set_st(c, 0, b);
    set_st(c, n, a);
    // the exact values travel with the registers
    if let Some(r) = sn {
        shadow_set(c, p0, r);
    }
    if let Some(r) = s0 {
        shadow_set(c, pn, r);
    }
}

/// FST/FSTP ST(i) source ST(0) (no pop here): the exact value moves; an SNaN raises IE and is
/// stored quieted; an empty ST(0) stores the indefinite (stack underflow).
fn fst_st(c: &mut CpuState, n: u32) {
    if !is_valid(c, 0) {
        let v = st(c, 0);
        let v = store_f64(c, v);
        set_st(c, n, v);
        return;
    }
    sw_set(c, sw::C1, 0);
    let mut raw = reg80(c, phys(c, 0));
    if let (Val::Nan { m, .. }, _) = f80::from_raw(&raw)
        && m & f80::QBIT == 0
    {
        raise(c, sw::IE);
        raw[7] |= 0x40;
    }
    set_raw(c, phys(c, n), &raw);
}

fn fxam(c: &mut CpuState) {
    let p = phys(c, 0);
    let raw = reg80(c, p);
    let c1 = if raw[9] & 0x80 != 0 { sw::C1 } else { 0 };
    let class = if c.x87.tags >> p & 1 == 0 {
        sw::C3 | sw::C0 // empty
    } else {
        match f80::from_raw(&raw) {
            (Val::Bad, _) => 0, // unsupported
            (Val::Nan { .. }, _) => sw::C0,
            (Val::Inf(_), _) => sw::C2 | sw::C0,
            (Val::Zero(_), _) => sw::C3,
            // (double subnormals are normal extended values)
            (_, true) => sw::C3 | sw::C2,
            _ => sw::C2,
        }
    };
    sw_set(c, sw::CC, class | c1);
}

/// Load a float from memory for FLD: SNaNs raise IE and are quieted; denormals raise DE.
fn fld_value(c: &mut CpuState, x: f64) -> f64 {
    if is_snan(x) {
        raise(c, sw::IE);
        quiet(x)
    } else {
        x
    }
}

/// `size`: the memory operand's size (decode.rs `x87_mem_size`): FLDENV/FNSTENV and
/// FRSTOR/FNSAVE take the 16-bit images (14 / 94 bytes) under an operand-size prefix.
unsafe fn exec_mem(c: &mut CpuState, esc: u16, r: u8, addr: u64, size: u8) -> Result<(), Fault> {
    // SAFETY: the x87 memory operand at `addr`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match (esc, r) {
            (0 | 2 | 4 | 6, _) => {
                // (a denormal operand is not reported next to a NaN: Rosetta agrees)
                let (b, db) = mem_val(esc, addr);
                let (a, da) = st80(c, 0);
                match r {
                    2 | 3 => {
                        compare_de(c, a, b, da || db);
                        compare(c, a, b, false);
                        if r == 3 {
                            pop(c);
                        }
                    }
                    _ => {
                        let v = arith(c, r, a, b, da || db);
                        set_st80(c, 0, v);
                    }
                }
            }
            (1, 0) => {
                sw_set(c, sw::C1, 0);
                let x = mem_operand(c, 0, addr, true);
                let x = fld_value(c, x);
                push(c, x);
            }
            (5, 0) => {
                sw_set(c, sw::C1, 0);
                let x = mem_operand(c, 4, addr, true);
                let x = fld_value(c, x);
                push(c, x);
            }
            (3, 5) => {
                sw_set(c, sw::C1, 0);
                let mut b = [0u8; 10];
                for (k, v) in b.iter_mut().enumerate() {
                    *v = mem::read(addr + k as u64, 1) as u8;
                }
                // loaded exactly (kept when the double does not represent it); PE comes with
                // a narrowing store, as on hardware
                push_raw(c, &b);
            }
            (7, 4) => {
                sw_set(c, sw::C1, 0);
                let mut b = [0u8; 10];
                for (k, v) in b.iter_mut().enumerate() {
                    *v = mem::read(addr + k as u64, 1) as u8;
                }
                // 18 digits need up to 60 bits: kept exactly when the double does not hold
                // the integer, as FILD m64 (Rosetta loads them exactly; exec_fuzz)
                let x = bcd_to_f64(&b);
                push(c, x);
                let v = bcd_to_i64(&b);
                if x as i128 != v as i128 {
                    shadow_set_int(c, phys(c, 0), v);
                }
            }
            (3, 0) => {
                sw_set(c, sw::C1, 0);
                push(c, mem::read(addr, 4) as u32 as i32 as f64);
            }
            (7, 0) => {
                sw_set(c, sw::C1, 0);
                push(c, mem::read(addr, 2) as u16 as i16 as f64);
            }
            (7, 5) => {
                sw_set(c, sw::C1, 0);
                let v = mem::read(addr, 8) as i64;
                push(c, v as f64);
                // (as i128: `as i64` saturates, so i64::MAX would round-trip through 2^63)
                if (v as f64) as i128 != v as i128 {
                    shadow_set_int(c, phys(c, 0), v);
                }
            }
            (1, 2) | (1, 3) => {
                let b = match kept_st0(c) {
                    Some(v) => store_narrow(c, v, f80::F32) as u32,
                    None => {
                        let x = st(c, 0);
                        to_f32_bits(c, x)
                    }
                };
                if held(c) {
                    return Ok(());
                }
                mem::write(addr, 4, b as u64);
                if r == 3 {
                    pop(c);
                }
            }
            (5, 2) | (5, 3) => {
                // a kept value is rounded by RC (PE, C1 when rounded up in magnitude: Rosetta
                // agrees, tests/x87_m80.rs; OE/UE beyond the double range)
                let b = match kept_st0(c) {
                    Some(v) => store_narrow(c, v, f80::F64),
                    None => {
                        let x = st(c, 0);
                        store_f64(c, x).to_bits()
                    }
                };
                if held(c) {
                    return Ok(());
                }
                mem::write(addr, 8, b);
                if r == 3 {
                    pop(c);
                }
            }
            (3, 7) => {
                sw_set(c, sw::C1, 0);
                let x = st(c, 0);
                let b = shadow_of_st0(c).unwrap_or_else(|| f64_to_ext80(x));
                if held(c) {
                    return Ok(());
                }
                for (k, v) in b.iter().enumerate() {
                    mem::write(addr + k as u64, 1, *v as u64);
                }
                pop(c);
            }
            (7, 6) => {
                // a kept exact value (FBLD/FILD m64 beyond 53 bits, FLD m80) stores exactly
                let b = match kept_st0(c) {
                    Some(v) => {
                        let x = st(c, 0);
                        val_to_bcd(c, v, x)
                    }
                    None => {
                        let x = st(c, 0);
                        f64_to_bcd(c, x)
                    }
                };
                if held(c) {
                    return Ok(());
                }
                for (k, v) in b.iter().enumerate() {
                    mem::write(addr + k as u64, 1, *v as u64);
                }
                pop(c);
            }
            // FIST/FISTP/FISTTP m16/m32/m64
            (3, 1..=3) | (7, 1..=3) | (5, 1) | (7, 7) => {
                // the exact value (a kept FILD m64 / FLD m80 value is stored exactly when it
                // is an integer in range)
                let (x, _) = st80(c, 0);
                let (bits, size) = match esc {
                    3 => (32, 4),
                    5 => (64, 8),
                    _ if r == 7 => (64, 8),
                    _ => (16, 2),
                };
                let rcm = if r == 1 { 3 } else { rc(c) };
                let v = to_int80(c, x, rcm, bits);
                if held(c) {
                    return Ok(());
                }
                mem::write(addr, size, v);
                if r != 2 {
                    pop(c);
                }
            }
            (1, 4) | (5, 4) => {
                // FLDENV / FRSTOR: the image read into the 32-bit layout
                let (env, regs) = image_sizes(esc, size);
                let mut b = [0u8; 108];
                for (k, v) in b[..env + regs].iter_mut().enumerate() {
                    *v = mem::read(addr + k as u64, 1) as u8;
                }
                let b = if env == ENV16 { env16_to_32(&b) } else { b };
                if esc == 1 {
                    load_env(c, &b[..28]);
                } else {
                    load_fsave_image(c, &b);
                }
            }
            (1, 6) | (5, 6) => {
                // FNSTENV / FNSAVE
                let (env, regs) = image_sizes(esc, size);
                let b = if esc == 1 {
                    fsave_image_env(c)
                } else {
                    fsave_image(c)
                };
                let b = if env == ENV16 { env32_to_16(&b) } else { b };
                for (k, v) in b[..env + regs].iter().enumerate() {
                    mem::write(addr + k as u64, 1, *v as u64);
                }
                if esc == 1 {
                    // FNSTENV masks every exception (with the switch, ES and B follow: measured)
                    c.x87_cw_sw |= 0x3f;
                    if c.fpx != 0 {
                        c.x87_cw_sw = crate::fpx::x87_es(c.x87_cw_sw);
                    }
                } else {
                    finit(c);
                }
            }
            (1, 5) => {
                let v = mem::read(addr, 2) as u32;
                c.x87_cw_sw = (c.x87_cw_sw & 0xffff_0000) | v;
            }
            (1, 7) => mem::write(addr, 2, cw(c) as u64),
            (5, 7) => mem::write(addr, 2, get_sw(c) as u64),
            _ => return Err(Fault::InvalidOpcode),
        }
    }
    Ok(())
}
