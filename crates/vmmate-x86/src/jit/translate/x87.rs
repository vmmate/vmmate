//! Native x87 fast paths.
//!
//! The common x87 instructions (loads, stores, FILD/FIST, register moves, FXCH, FCHS/FABS,
//! FLDZ/FLD1, compares (FCOM/FUCOM/FCOMI/FUCOMI and their popping forms) and FADD/FSUB/FMUL/
//! FDIV in all their forms) run in generated code instead of the interpreter helper (a helper
//! round trip spills and reloads every guest register, ~15 ns). Each fast path produces
//! exactly what `crate::x87` computes (exact extended arithmetic, `crate::x87::f80`): the same
//! register stack, tags, TOP, C1 and PE (FADD/FSUB via TwoSum, FMUL/FDIV via an FMA residual),
//! and the exact-value rule for FILD m64 / FISTP m64 (memory moves through the FPU, kept in
//! `X87::exact_m`). The doubles are the x87's results wherever the fast paths run: 24-bit
//! precision control (Direct3D 9's default) rounds the double result to 24 bits, any rounding
//! control steps the nearest result toward the exact one, and under 64-bit precision only
//! exact results stay. Anything else branches to the helper before any state changes: an
//! inexact result with PE unmasked or under 64-bit precision, a register holding a kept
//! exact value, stack under/overflow, signalling NaNs, invalid operations and division by
//! zero with the exception unmasked, tiny operands and results, results beyond the double
//! range, denormal memory operands with DE unmasked, out-of-range integer stores, and
//! single-precision stores that underflow or overflow while UE or OE is unmasked.

use super::*;
use crate::x87::x87off;

/// Control word (low half) and status word (high half).
const CS: R = X16;
const TOP: R = T0;
const TAGS: R = T1;
const P: R = T2;
const FA: V = 18;
const FB: V = 19;
const FR: V = 20;
const FE: V = 21;
const FT: V = 22;
const FU: V = 23;
/// x30: scratch in out-of-line cases (no value lives in it across instructions; BLs to the
/// stubs set it)
const LR: R = 30;

/// Status-word bits within `x87_cw_sw`.
const SW_PE: u64 = 1 << (16 + 5);
const SW_UE: u64 = 1 << (16 + 4);
const SW_OE: u64 = 1 << (16 + 3);
const SW_C1: u64 = 1 << (16 + 9);
const SW_IE: u64 = 1 << 16;
const SW_DE: u64 = 1 << (16 + 1);
const SW_ZE: u64 = 1 << (16 + 2);

/// 2^-900 (as `crate::x87`'s SMALL): FMA residuals of smaller products/quotients may
/// underflow, the interpreter handles those.
const SMALL_BITS: u64 = (1023 - 900) << 52;

#[derive(Default)]
pub(super) struct Slow {
    /// B.cond / CBZ / CBNZ positions (imm19) of branches to the slow path.
    pub(super) b19: Vec<usize>,
    /// TBZ / TBNZ positions (imm14).
    pub(super) b14: Vec<usize>,
    /// Rare cases, emitted out of line ([`Tr::x87_tails`]): the fast path stays straight-line
    /// code, as before the special operands were translated (with them inline, an i386 game
    /// ran at half its frame rate, x86-emulator.md 10.27/10.28).
    cold: Vec<Cold>,
}

impl Slow {
    pub(super) fn new() -> Self {
        Slow {
            b19: Vec::new(),
            b14: Vec::new(),
            cold: Vec::new(),
        }
    }

    pub(super) fn has_cold(&self) -> bool {
        !self.cold.is_empty()
    }
}

/// An out-of-line case: `at` are the branch positions that enter it (B.cond, CBZ/CBNZ or
/// TBZ/TBNZ), `back` where it continues in the fast path (filled in when that position is
/// known).
struct Cold {
    at: Vec<usize>,
    back: usize,
    what: ColdKind,
}

#[derive(Clone, Copy)]
enum ColdKind {
    /// a memory operand whose bits (`R`, m32/m64 size `u8`) have an exponent field of zero or
    /// all ones (X17 = the field - 1, 32-bit): a zero, an infinity or a quiet NaN continues, a
    /// signalling NaN takes the slow path, a denormal raises DE (masked, else the slow path)
    /// unless ST(`Option`)'s value is a NaN (the interpreter reports no DE next to a NaN)
    MemEdge(R, u8, Option<u32>),
    /// arith (`!scr`): operands outside the host-safe range (`>= 2^1023` for add/sub,
    /// `< 2^-511` or `>= 2^511` for mul/div, or NaN/infinite; `FT` = max(|a|, |b|)).
    /// NaNs and infinities produce the result and jump to `c.back`. For finite out-of-range
    /// operands: add/sub (`None`) takes the slow path directly (rejoining after the op lets
    /// TwoSum's `bb = r - x` overflow into MXCSR); mul/div (`Some((resume, after_op))`) jumps
    /// to `resume` on a zero operand (no FPSR access), else runs the host op with FPSR saved
    /// and restored except for the op's `IXC` (`FPSR = saved | (FPSR & 0x10)` — no
    /// `MXCSR.OE`/`UE` from a finite operation, `PE` left as the fast path) and rejoins at
    /// `after_op` (FMA residuals are exact and cannot overflow).
    ArWide(u8, V, V, Option<(usize, usize)>),
    /// arith: a zero divisor (x, y)
    Zdiv(V, V),
    /// FMUL: a product below 2^-900 (`Config::x87_window`: or from 2^1023): exact zero from a
    /// zero operand (x, y) continues, else the slow path
    MulTiny(V, V),
    /// compare: unordered (`quiet`; the slow path when one of the first `u8` of these ST(i)
    /// has a kept value)
    ComUn(bool, ([u32; 2], u8)),
    /// FCOMI/FUCOMI: unordered (as `ComUn`)
    ComiUn(bool, ([u32; 2], u8)),
    /// compare: equal doubles; with a kept value among the first `u8` of these ST(i) (the
    /// second operand is the memory operand in FB when `u8` is 1) the exact values decide
    /// ([`Tr::kept_eq`]: NZCV as FCMP's for them), else NZCV kept
    KeptEq(([u32; 2], u8)),
    /// FST/FSTP m32 (`true`) / m64 with exact_mask nonzero (in X17): ST(0)'s kept value
    /// rounded to the format by RC ([`Tr::st_kept`]), then the store at `usize`; none kept
    /// for ST(0): back
    StKept(bool, usize),
    /// FST m32: double outside 2^-126..2^127 (biased exponent not in 897..=1149): +-0.0 jumps
    /// back to the inline convert at `usize` without touching FPSR; everything else (would
    /// round to a float denormal/zero, near FLT_MAX/overflow at e >= 1150, double denormal,
    /// +-inf) runs FCVT S<-D/D<-S with FPSR saved and restored except for the convert's `IXC`
    /// (`FPSR = saved | (FPSR & 0x10)` — no `MXCSR.UE`/`OE`, `PE` left as the fast path does).
    F32Wide(usize),
    /// FST m32: the float is a zero/denormal or an infinity (exponent field in X17 - 1)
    F32Edge,
    /// FST/FSTP m64 with UE unmasked (the double's bits in P): a zero or a value from the
    /// double's normal range up continues, a denormal double takes the slow path
    St64Ue,
    /// a store or move of a NaN in FA (m32: `true`, its float into P)
    StNan(bool),
    /// `Config::x87_fpcr_free`, outside the x87 zone: FA's bits in P have an all-ones exponent
    /// (an infinity goes back, a quiet NaN goes back as it is, a signalling one to the helper)
    StNanBits,
    /// a register with an exact value kept (exact_mask nonzero, in X17): the slow path when it
    /// is one of the first `u8` of these ST(i)
    NoExact([u32; 2], u8),
    /// `Config::x87_kept`: FADD/FSUB/FSUBR/FMUL (`u8` as [`Tr::arith`]) of ST(`u32`) and ST(i)
    /// (`Option`; None: the memory operand in FB) with exact_mask nonzero (in X17), FA and FB
    /// loaded: [`Tr::kept_arith`], then a branch to `usize` (the arithmetic's end)
    KeptArith(u8, u32, Option<u32>, usize),
    /// copy the exact value of register .1 to register .0 (exact_mask nonzero in X17)
    CopyExact(R, R),
    /// FST/FSTP ST(i) (`u32`, pop) with exact_mask nonzero: the move with its kept value, a
    /// signalling NaN the slow path (tested in integer registers), then a branch to `usize`
    StStKept(u32, bool, usize),
    /// a compare with exact_mask nonzero (in X17): the slow path when one of the first `u8` of
    /// these ST(i) has a kept 80-bit value that is no normal finite one (a signalling NaN must
    /// not reach FCMP: the host's IOC is MXCSR.IE; a denormal raises DE, an unsupported
    /// encoding IE in the interpreter; mutation states found the DE)
    KeptNan(([u32; 2], u8)),
    /// drop the register's exact value (exact_mask nonzero in X17)
    ClearExact(R),
    /// swap the exact values of two registers (exact_mask nonzero in X17)
    SwapExact(R, R),
    /// FCHS (true) / FABS of ST(0) with exact_mask nonzero in X17
    SignExact(bool),
    /// directed rounding of an arithmetic result (RC in X17; destination ST(i), FADD/FSUB's
    /// operands)
    Directed(u32, Option<(V, V)>),
    /// FST m32 under a directed RC (RC in X17)
    F32Directed,
    /// FISTP m64 with exact_mask nonzero (in X17): ST(0)'s kept 80-bit value as the integer
    /// in P when it is one that fits (else the slow path), a kept FILD m64 integer as it is,
    /// C1 cleared, then back to the store; neither kept for ST(0): back to the double's path
    /// at `usize`
    FistKept(usize),
    /// FILD m64 of a value of 2^53 or more in magnitude (the exact integer in AD, P the new
    /// top): kept unless the double holds it
    FildBig,
    /// arith under 64-bit precision with a result inexact at 53 bits (kind, destination
    /// ST(i), x, y as [`Tr::arith`]): FADD/FSUB/FMUL rounded to 64 bits natively, with
    /// `Config::x87_kept` also FDIV/FDIVR and FSQRT (kind 8, x = y = ST(0))
    /// ([`Tr::pc64_cold`])
    Pc64(u8, u32, V, V),
    /// FSIN/FCOS/FSINCOS/FPTAN (`u8` as [`Kind::Trig`]) of an x (FA) outside the kernel's
    /// range (biased exponent - EXP_LO in X17, 32-bit): below it the results x / 1 / x (and
    /// 1 pushed by FSINCOS) with PE unless x is a zero, above it the slow path
    TrigEdge(u8),
}

/// Upper bound of one instruction's tail (cold cases + the helper call), checked in debug
/// builds; [`Tr::x87_tails_if_far`] sizes the pending tails with it.
const TAIL_MAX: usize = 1536;
/// The same with a [`ColdKind::KeptArith`] case (`Config::x87_kept`; never in a screened run's
/// first pass, x87run.rs).
const TAIL_MAX_KEPT: usize = 2560;

fn tail_max(cold: &[Cold]) -> usize {
    if cold
        .iter()
        .any(|c| matches!(c.what, ColdKind::KeptArith(..)))
    {
        TAIL_MAX_KEPT
    } else {
        TAIL_MAX
    }
}

/// An x87 instruction's out-of-line code, emitted at the block's end (or before a long
/// block's later code, [`Tr::x87_tails`]): its cold cases, then its slow path (the interpreter
/// helper) and a branch back to `done`.
pub(super) struct Tail {
    addr: u64,
    inst: Inst,
    b19: Vec<usize>,
    b14: Vec<usize>,
    cold: Vec<Cold>,
    done: usize,
    /// where the instruction's code starts (TBZ/TBNZ reach 32 KB)
    start: usize,
    /// `Config::x87_vcache`: the copies valid at `done` (run slots) and the next
    /// instruction's entry offset, reloaded after the helper when it is carried
    vc: u8,
    off: u8,
    /// `Config::x87_screen_run`: in a run's first pass (its index): the slow path rolls back
    /// (translate/x87run.rs) instead of calling the helper
    scr: Option<usize>,
    /// `Config::x87_neon_fcomi`: an FCOMI/FUCOMI(P) whose flags the next instruction reads in
    /// NZCV (`NZ_FCMP`): the helper path sets NZCV from RFLAGS before it goes back
    nz_fcmp: bool,
    /// Arithmetic flags were statically dead entering this instruction.
    dead: bool,
}

impl Tail {
    /// Whether this tail or any of its cold cases rejoins the main body at or after `byte_off`.
    pub(super) fn joins_at_or_after(&self, byte_off: usize) -> bool {
        self.done >= byte_off || self.cold.iter().any(|c| c.back >= byte_off)
    }
}

/// What an instruction does, for the emitters below.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    /// FLD m64 / m32 (bytes).
    LdF(u8),
    /// FILD m16 / m32 / m64 (bytes).
    LdI(u8),
    /// FST/FSTP m64 / m32 (bytes, pop).
    StF(u8, bool),
    /// FIST/FISTP m32, FISTP m64 (bytes, pop).
    StI(u8, bool),
    /// FLD ST(i).
    LdSt(u32),
    /// FST/FSTP ST(i) (pop).
    StSt(u32, bool),
    Fxch(u32),
    /// FCHS (true) / FABS.
    Sign(bool),
    /// FLDZ (false) / FLD1.
    Const(bool),
    /// Arithmetic: kind (0 add, 1 mul, 4 a-b, 5 b-a, 6 a/b, 7 b/a), destination ST(i),
    /// a = ST(i), b = operand; pop.
    Arith {
        kind: u8,
        dst: u32,
        src: ArSrc,
        pop: bool,
    },
    /// FCOM/FCOMP/FCOMPP/FUCOM/FUCOMP/FUCOMPP: ST(0) against the operand into C3/C2/C0
    /// (C1 cleared), then `pops` pops. NaNs (IE, unordered) take the slow path.
    Com {
        src: ArSrc,
        pops: u8,
        /// FUCOM/FUCOMP/FUCOMPP: unordered compares raise IE only for signalling NaNs
        quiet: bool,
    },
    /// FCOMI/FCOMIP/FUCOMI/FUCOMIP ST(0), ST(i): ZF/PF/CF (OF/SF/AF cleared, C1 cleared),
    /// then a pop when `pop`. One game's i386 code ran 12.9 M FUCOMIP and 1.3 M FCOMIP through the
    /// helper (games-steam.md).
    ComI {
        n: u32,
        pop: bool,
        quiet: bool,
    },
    /// FPREM (false) / FPREM1 (true): exact remainder of ST(0) by ST(1) with the quotient's
    /// low bits in C0/C3/C1, for normal operands whose exponents differ by less than 64.
    Prem(bool),
    /// FSQRT (finite ST(0) >= 2^-900; else the slow path).
    Sqrt,
    /// FSIN (0), FCOS (1), FSINCOS (2), FPTAN (3) of ST(0) with 2^-27 <= |x| < 2^40 (as
    /// crate::x87::trig, to the bit) or |x| < 2^-27 (out of line: x, 1, x); NaNs,
    /// infinities and larger values take the slow path. One game ran 0.59 M FSINCOS and
    /// FSIN/FCOS a run through the helper (x86-emulator.md 10.28).
    Trig(u8),
    /// FXAM: ST(0)'s class into C3/C2/C0 and its sign into C1 (crate::x87::fxam).
    Xam,
    /// FRNDINT (ST(0) rounded by RC; PE and C1 as crate::x87).
    Rndint,
    /// FLD m80 of a normal value in the double exponent range (rounded to nearest-even, the
    /// exact value kept in `X87::exact_m`/`exact_se` when the double is not exact) or a zero;
    /// anything else takes the slow path.
    LdE,
    /// FSTP m80 of a normal double, a zero or (slow path) anything else, when ST(0) has no
    /// exact value kept.
    StE,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ArSrc {
    /// ST(i)
    St(u32),
    /// m32 / m64 float (bytes)
    Mem(u8),
    /// m16 / m32 integer (bytes): FIADD/FIMUL/FISUB(R)/FIDIV(R), exact as a double
    MemI(u8),
}

/// Does the x87 instruction `code` write C1 without reading it, on its fast path and in the
/// interpreter (`Config::x87_pe_sticky`: a C1 the next instruction replaces is not computed)?
pub(super) fn writes_c1(code: u16) -> bool {
    matches!(
        classify(code),
        Some(
            Kind::LdF(_)
                | Kind::LdI(_)
                | Kind::StF(..)
                | Kind::StI(..)
                | Kind::LdSt(_)
                | Kind::StSt(..)
                | Kind::Fxch(_)
                | Kind::Sign(_)
                | Kind::Const(_)
                | Kind::Arith { .. }
                | Kind::Com { .. }
                | Kind::ComI { .. }
        )
    )
}

/// `Config::x87_screen_run` (translate/x87run.rs): the forms a screened run may hold (they
/// change nothing but x87 state), `Some(true)` for its arithmetic; None for every other form.
pub(super) fn screenable(code: u16, i: &Inst) -> Option<bool> {
    let mem = matches!(i.ops[0], Operand::Mem(_));
    Some(match classify(code)? {
        Kind::LdF(4 | 8) | Kind::LdI(2 | 4) => {
            if !mem {
                return None;
            }
            false
        }
        Kind::Const(_) | Kind::LdSt(_) | Kind::StSt(..) | Kind::Fxch(_) | Kind::Sign(_) => false,
        Kind::Com { src, .. } => {
            if matches!(src, ArSrc::Mem(_)) && !mem {
                return None;
            }
            false
        }
        Kind::Arith { src, .. } => {
            if matches!(src, ArSrc::Mem(_) | ArSrc::MemI(_)) && !mem {
                return None;
            }
            true
        }
        _ => return None,
    })
}

/// `Config::x87_vcache`: the forms that keep the stack copies, with the change of TOP on their
/// fast path (pushes -1, pops +1); None for every other form.
fn vc_delta(k: Kind) -> Option<i32> {
    Some(match k {
        Kind::LdF(_) | Kind::LdI(_) | Kind::LdSt(_) | Kind::Const(_) => -1,
        Kind::StF(_, pop) | Kind::StI(_, pop) | Kind::StSt(_, pop) => pop as i32,
        Kind::Arith { pop, .. } => pop as i32,
        Kind::Com { pops, .. } => pops as i32,
        Kind::ComI { pop, .. } => pop as i32,
        Kind::Fxch(_) | Kind::Sign(_) => 0,
        _ => return None,
    })
}

pub(super) fn classify(code: u16) -> Option<Kind> {
    let esc = (code >> 8) & 7;
    let modrm = code as u8;
    let r = (modrm >> 3) & 7;
    let n = (modrm & 7) as u32;
    let arith = |r: u8| matches!(r, 0 | 1 | 4..=7);
    if modrm < 0xc0 {
        return Some(match (esc, r) {
            (5, 0) => Kind::LdF(8),
            (1, 0) => Kind::LdF(4),
            (7, 0) => Kind::LdI(2),
            (3, 0) => Kind::LdI(4),
            (7, 5) => Kind::LdI(8),
            (5, 2) | (5, 3) => Kind::StF(8, r == 3),
            (1, 2) | (1, 3) => Kind::StF(4, r == 3),
            (3, 2) | (3, 3) => Kind::StI(4, r == 3),
            (7, 7) => Kind::StI(8, true),
            (3, 5) => Kind::LdE,
            (3, 7) => Kind::StE,
            (0, 2) | (0, 3) => Kind::Com {
                src: ArSrc::Mem(4),
                pops: (r == 3) as u8,
                quiet: false,
            },
            (4, 2) | (4, 3) => Kind::Com {
                src: ArSrc::Mem(8),
                pops: (r == 3) as u8,
                quiet: false,
            },
            (0, r) if arith(r) => Kind::Arith {
                kind: r,
                dst: 0,
                src: ArSrc::Mem(4),
                pop: false,
            },
            (4, r) if arith(r) => Kind::Arith {
                kind: r,
                dst: 0,
                src: ArSrc::Mem(8),
                pop: false,
            },
            (2, r) if arith(r) => Kind::Arith {
                kind: r,
                dst: 0,
                src: ArSrc::MemI(4),
                pop: false,
            },
            (6, r) if arith(r) => Kind::Arith {
                kind: r,
                dst: 0,
                src: ArSrc::MemI(2),
                pop: false,
            },
            _ => return None,
        });
    }
    Some(match (esc, r) {
        // FCOM / FCOMP ST(i) (DC D0+i / DC D8+i / DE D0+i are aliases), FUCOM / FUCOMP
        (0, 2) | (4, 2) | (5, 4) => Kind::Com {
            src: ArSrc::St(n),
            pops: 0,
            quiet: esc == 5,
        },
        (0, 3) | (4, 3) | (6, 2) | (5, 5) => Kind::Com {
            src: ArSrc::St(n),
            pops: 1,
            quiet: esc == 5,
        },
        // FCOMPP (DE D9), FUCOMPP (DA E9)
        (6, 3) | (2, 5) if n == 1 => Kind::Com {
            src: ArSrc::St(1),
            pops: 2,
            quiet: esc == 2,
        },
        // FUCOMI (DB E8+i), FCOMI (DB F0+i), FUCOMIP (DF E8+i), FCOMIP (DF F0+i)
        (3, 5) | (3, 6) | (7, 5) | (7, 6) => Kind::ComI {
            n,
            pop: esc == 7,
            quiet: r == 5,
        },
        // FPREM (D9 F8), FPREM1 (D9 F5): what fmod compiles to
        (1, 7) if n == 0 => Kind::Prem(false),
        (1, 6) if n == 5 => Kind::Prem(true),
        (1, 7) if n == 2 => Kind::Sqrt,
        (1, 7) if n == 6 => Kind::Trig(0),
        (1, 7) if n == 7 => Kind::Trig(1),
        (1, 7) if n == 3 => Kind::Trig(2),
        (1, 6) if n == 2 => Kind::Trig(3),
        (1, 7) if n == 4 => Kind::Rndint,
        (1, 4) if n == 5 => Kind::Xam,
        (0, r) if arith(r) => Kind::Arith {
            kind: r,
            dst: 0,
            src: ArSrc::St(n),
            pop: false,
        },
        (4, r) | (6, r) if arith(r) => Kind::Arith {
            kind: if r >= 4 { r ^ 1 } else { r },
            dst: n,
            src: ArSrc::St(0),
            pop: esc == 6,
        },
        (1, 0) => Kind::LdSt(n),
        (1, 1) => Kind::Fxch(n),
        (5, 2) => Kind::StSt(n, false),
        (5, 3) => Kind::StSt(n, true),
        (1, 4) if n <= 1 => Kind::Sign(n == 0),
        (1, 5) if n == 0 || n == 6 => Kind::Const(n == 0),
        _ => return None,
    })
}

/// Diagnostics (`VMMATE_X86_HELPER_WHY`): the first condition that sends the fast path of
/// x87 instruction `i` (escape code `code`) to the interpreter helper in state `c` (before the
/// instruction), in the fast paths' own order; "fast" when none does (a stale translation or
/// a form translated without a fast path). Reads the memory operand with fault-safe copies.
pub(crate) fn slow_reason(c: &crate::CpuState, i: &Inst, code: u16) -> &'static str {
    use crate::x87::f80;
    let Some(k) = classify(code) else {
        return "untranslated";
    };
    let cw = c.x87_cw_sw & 0xffff;
    let pe_masked = cw & 0x20 != 0;
    let rc = ((cw >> 10) & 3) as u16;
    let pc = match (cw >> 8) & 3 {
        0 => 24,
        2 => 53,
        _ => 64,
    };
    let x = &c.x87;
    let phys = |n: u32| (x.top + n) & 7;
    let valid = |p: u32| x.tags >> p & 1 != 0;
    let kept = |p: u32| x.exact_mask >> p & 0x101 != 0;
    let snan = |v: f64| v.is_nan() && v.to_bits() & (1 << 51) == 0;
    // (value, denormal in its memory format)
    let mem_float = |n: u8| -> Result<(f64, bool), &'static str> {
        let Operand::Mem(m) = i.ops[0] else {
            return Err("no-mem");
        };
        let a = crate::interp::ea(c, &m);
        let mut b = [0u8; 8];
        if !super::super::xcopy::copy(&mut b[..n as usize], a) {
            return Err("mem-unreadable");
        }
        let bits = u64::from_le_bytes(b);
        let (v, e, f, quiet) = if n == 8 {
            (
                f64::from_bits(bits),
                bits >> 52 & 0x7ff,
                bits & ((1 << 52) - 1),
                bits >> 51 & 1,
            )
        } else {
            (
                f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
                bits >> 23 & 0xff,
                bits & ((1 << 23) - 1),
                bits >> 22 & 1,
            )
        };
        if v.is_nan() && quiet == 0 {
            return Err("mem-snan");
        }
        Ok((v, e == 0 && f != 0))
    };
    let mem_int = |n: u8| -> Result<f64, &'static str> {
        let Operand::Mem(m) = i.ops[0] else {
            return Err("no-mem");
        };
        let mut b = [0u8; 8];
        if !super::super::xcopy::copy(&mut b[..n as usize], crate::interp::ea(c, &m)) {
            return Err("mem-unreadable");
        }
        let sh = 64 - 8 * n as u32;
        Ok(((u64::from_le_bytes(b) << sh) as i64 >> sh) as f64)
    };
    let push_ok = || !valid(phys(7));
    let de_masked = cw & 2 != 0;
    // a register operand: empty, or a value its double does not hold
    let reg = |n: u32| -> Result<f64, &'static str> {
        let p = phys(n);
        if !valid(p) {
            Err("empty")
        } else if kept(p) {
            Err("exact")
        } else {
            Ok(x.st[p as usize])
        }
    };
    // an inexact result: PE unmasked or 64-bit precision take the interpreter
    let inexact = || {
        if !pe_masked {
            "cw-pm"
        } else if pc == 64 {
            "pc64-inexact"
        } else {
            "fast"
        }
    };
    match k {
        Kind::LdF(n) => match mem_float(n) {
            Err(r) => r,
            Ok((_, true)) if !de_masked => "mem-denormal-de",
            Ok(_) if !push_ok() => "push-full",
            Ok(_) => "fast",
        },
        Kind::LdI(_) | Kind::Const(_) => {
            if push_ok() {
                "fast"
            } else {
                "push-full"
            }
        }
        Kind::LdSt(n) => {
            if !valid(phys(n)) {
                "empty"
            } else if !push_ok() {
                "push-full"
            } else {
                "fast"
            }
        }
        Kind::Arith { kind, dst, src, .. } => {
            let (b, den) = match src {
                ArSrc::Mem(n) => match mem_float(n) {
                    Ok(v) => v,
                    Err(r) => return r,
                },
                ArSrc::MemI(n) => match mem_int(n) {
                    Ok(v) => (v, false),
                    Err(r) => return r,
                },
                ArSrc::St(n) => match reg(n) {
                    Ok(v) => (v, false),
                    Err(r) => return r,
                },
            };
            let a = match reg(dst) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if a.is_nan() || b.is_nan() {
                return if snan(a) || snan(b) {
                    "op-snan"
                } else {
                    "fast"
                };
            }
            if den && !de_masked {
                return "mem-denormal-de";
            }
            let (p, q) = if matches!(kind, 5 | 7) {
                (b, a)
            } else {
                (a, b)
            };
            if !a.is_finite() || !b.is_finite() {
                let r = match kind {
                    0 => p + q,
                    4 | 5 => p - q,
                    1 => p * q,
                    _ => p / q,
                };
                return if r.is_nan() && cw & 1 == 0 {
                    "inf-invalid-ie"
                } else {
                    "fast"
                };
            }
            let small = f64::from_bits(SMALL_BITS);
            let r = match kind {
                0 => p + q,
                4 | 5 => p - q,
                1 => {
                    let r = p * q;
                    if r.abs() < small && p != 0.0 && q != 0.0 {
                        return "mul-tiny";
                    }
                    r
                }
                _ => {
                    if q == 0.0 {
                        return if p == 0.0 {
                            "div-invalid"
                        } else if cw & 4 == 0 {
                            "div-zero-ze"
                        } else {
                            "fast"
                        };
                    }
                    let r = p / q;
                    if p != 0.0 && (p.abs() < small || r.abs() < small) {
                        return "div-tiny";
                    }
                    r
                }
            };
            if pc == 24 && r != 0.0 && r.abs() < f64::MIN_POSITIVE {
                return "pc24-subnormal";
            }
            if !r.is_finite() {
                return "overflow";
            }
            // the exact result at the precision and rounding control (the interpreter's)
            let (fp, fq) = (f80::from_f64(p), f80::from_f64(q));
            let res = match kind {
                0 => f80::add(fp, fq, rc),
                4 | 5 => f80::add(fp, fq.negate(), rc),
                1 => f80::mul(fp, fq),
                _ => f80::div(fp, fq),
            };
            let f80::Res::Num {
                neg,
                e,
                sig,
                sticky,
            } = res
            else {
                return "fast";
            };
            let rr = f80::round(neg, e, sig, sticky, f80::ext(pc), rc);
            if !rr.inexact {
                return "fast";
            }
            if pe_masked && pc == 64 && !matches!(kind, 6 | 7) {
                // native (Tr::pc64_cold) unless the double result is below 2^-959
                return if r.abs() < f64::from_bits(64 << 52) {
                    "pc64-edge"
                } else {
                    "fast"
                };
            }
            match inexact() {
                "fast" if rc != 0 => {
                    // a directed step into the subnormal range or to infinity
                    let v = crate::x87::ext80_to_f64(&f80::to_raw(rr.v));
                    if v.is_infinite() || v.abs() < f64::MIN_POSITIVE {
                        "rc-edge"
                    } else {
                        "fast"
                    }
                }
                r => r,
            }
        }
        Kind::Com { src, pops, quiet } => {
            // kept values compare through their doubles unless those are equal or unordered
            let reg = |n: u32| -> Result<f64, &'static str> {
                let p = phys(n);
                if valid(p) {
                    Ok(x.st[p as usize])
                } else {
                    Err("empty")
                }
            };
            let any_kept = match src {
                ArSrc::St(n) => kept(phys(0)) || kept(phys(n)),
                _ => kept(phys(0)),
            };
            let (bv, den) = match src {
                ArSrc::Mem(n) => match mem_float(n) {
                    Ok(v) => v,
                    Err(r) => return r,
                },
                ArSrc::MemI(n) => match mem_int(n) {
                    Ok(v) => (v, false),
                    Err(r) => return r,
                },
                ArSrc::St(n) => match reg(n) {
                    Ok(v) => (v, false),
                    Err(r) => return r,
                },
            };
            if pops == 2 && !valid(phys(1)) {
                return "empty";
            }
            let a = match reg(0) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if any_kept && (a.is_nan() || bv.is_nan() || (a == bv && !a.is_normal())) {
                return "exact";
            }
            if a.is_nan() || bv.is_nan() {
                if snan(a) || snan(bv) {
                    return "op-snan";
                }
                if !quiet && cw & 1 == 0 {
                    return "unordered-ie";
                }
                return "fast";
            }
            if den && !de_masked {
                return "mem-denormal-de";
            }
            "fast"
        }
        Kind::ComI { n, quiet, .. } => {
            if !valid(phys(0)) || !valid(phys(n)) {
                return "empty";
            }
            let (a, b) = (x.st[phys(0) as usize], x.st[phys(n) as usize]);
            if (kept(phys(0)) || kept(phys(n)))
                && (a.is_nan() || b.is_nan() || (a == b && !a.is_normal()))
            {
                return "exact";
            }
            if snan(a) || snan(b) {
                "op-snan"
            } else if (a.is_nan() || b.is_nan()) && !quiet && cw & 1 == 0 {
                "unordered-ie"
            } else {
                "fast"
            }
        }
        Kind::Prem(_) => {
            let (a, b) = match (reg(0), reg(1)) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(r), _) | (_, Err(r)) => return r,
            };
            let normal = |v: f64| v.is_normal();
            if !normal(a) || !normal(b) {
                return if a.is_nan() || b.is_nan() {
                    "op-nan"
                } else if a == 0.0 || b == 0.0 {
                    "op-zero"
                } else if a.is_infinite() || b.is_infinite() {
                    "op-inf"
                } else {
                    "op-denormal"
                };
            }
            let d = (a.to_bits() >> 52 & 0x7ff) as i64 - (b.to_bits() >> 52 & 0x7ff) as i64;
            if d >= 64 {
                return "partial";
            }
            "fast-or-denormal-result"
        }
        Kind::StI(n, _) => {
            let p = phys(0);
            if !valid(p) {
                return "empty";
            }
            let v = x.st[p as usize];
            if x.exact_mask >> p & 1 != 0 {
                // an 80-bit value: stored natively when it is an integer that fits (m64)
                return if n == 8 { "exact-fraction" } else { "exact" };
            }
            if x.exact_mask >> p & 0x100 != 0 && n != 8 {
                return "exact";
            }
            if v.is_nan() {
                return "op-nan";
            }
            let r = match rc {
                0 => v.round_ties_even(),
                1 => v.floor(),
                2 => v.ceil(),
                _ => v.trunc(),
            };
            let lim = if n == 8 {
                (1u64 << 63) as f64
            } else {
                2147483648.0
            };
            if r >= lim || r < -lim {
                return "range";
            }
            if r != v && !pe_masked {
                "cw-pm"
            } else {
                "fast"
            }
        }
        Kind::StF(..) if valid(phys(0)) && kept(phys(0)) => {
            // rounded natively (Tr::st_kept) unless the result leaves the format's normal
            // range (or the 80-bit value is no normal one)
            "fast-or-kept-range"
        }
        Kind::Rndint | Kind::Sqrt | Kind::StF(..) => {
            let v = match reg(0) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if snan(v) {
                return "op-snan";
            }
            match k {
                Kind::StF(..) if v.is_nan() => "fast",
                Kind::StF(4, _) if (v as f32) as f64 != v => {
                    if !pe_masked {
                        "cw-pm"
                    } else if rc != 0 && (v as f32).is_infinite() {
                        "rc-overflow"
                    } else {
                        "fast"
                    }
                }
                Kind::StF(..) => "fast",
                _ if v.is_nan() => "op-nan",
                Kind::Sqrt if v < f64::from_bits(SMALL_BITS) => "tiny-or-negative",
                Kind::Sqrt if v.sqrt().mul_add(-v.sqrt(), v) != 0.0 => inexact(),
                Kind::Rndint if v.fract() != 0.0 && !pe_masked => "cw-pm",
                _ => "fast",
            }
        }
        Kind::Xam => match reg(0) {
            Err(r) => r,
            Ok(_) => "fast",
        },
        Kind::Trig(op) => match reg(0) {
            Err(r) => r,
            Ok(_) if op >= 2 && !push_ok() => "push-full",
            Ok(v) if v.is_nan() => "op-nan",
            Ok(v) if v.is_infinite() => "op-inf",
            Ok(v) if v.to_bits() >> 52 & 0x7ff >= crate::x87::trig::EXP_HI => "trig-large",
            Ok(v) if v != 0.0 && !pe_masked => "cw-pm",
            Ok(_) => "fast",
        },
        Kind::StSt(..) | Kind::Sign(_) | Kind::Fxch(_) => {
            if let Kind::Fxch(n) = k
                && !valid(phys(n))
            {
                return "empty";
            }
            let p = phys(0);
            if !valid(p) {
                "empty"
            } else if matches!(k, Kind::Sign(_)) && x.exact_mask >> p & 0x100 != 0 {
                "exact-int"
            } else if snan(x.st[p as usize]) && matches!(k, Kind::StSt(..)) {
                "op-snan"
            } else {
                "fast"
            }
        }
        Kind::LdE | Kind::StE => {
            if matches!(k, Kind::StE) && !valid(phys(0)) {
                "empty"
            } else {
                "other"
            }
        }
    }
}

impl Tr<'_> {
    /// Translate x87 instruction `i` (escape code `code`) with a native fast path and the
    /// interpreter helper as its slow path; false when there is no fast path for it.
    pub(super) fn x87(&mut self, addr: u64, i: &Inst, code: u16) -> bool {
        let Some(k) = classify(code) else {
            return false;
        };
        let mem = match i.ops[0] {
            Operand::Mem(m) => Some(m),
            _ => None,
        };
        let needs_mem = matches!(
            k,
            Kind::LdF(_)
                | Kind::LdE
                | Kind::StE
                | Kind::LdI(_)
                | Kind::StF(..)
                | Kind::StI(..)
                | Kind::Arith {
                    src: ArSrc::Mem(_) | ArSrc::MemI(_),
                    ..
                }
                | Kind::Com {
                    src: ArSrc::Mem(_),
                    ..
                }
        );
        if needs_mem && mem.is_none() {
            return false;
        }
        // Clear stale FOP before entering x87 so slow tails (`x87_tails`) and `fcomi` cannot
        // observe guest data in `FOP` (`f2_canon` already ran for `Op::X87(_)`; 0 words when clean).
        self.fop_clear_if_dirty();
        let start = self.a.pos();
        let mut s = Slow::default();
        // (Config::x87_neon_fcomi: an FCOMI's flags stay known and in NZCV, and an instruction
        // that writes none keeps them known: FOP and RFLAGS are only FCOMI's here and in the
        // helper)
        let fcomi = self.cfg.x87_neon && self.cfg.x87_neon_fcomi;
        let known0 = self.known;
        let mut fcmp_at = None;
        // the previous instruction's fast path ends here with CS, TOP and TAGS in their
        // registers: nothing ran in between (code is never rewound). This relies on `start`
        // being entered only by that fall-through and by the B back from the previous
        // instruction's tail (which reloads them): no other branch targets an instruction's
        // start inside a block (the loop back-edge goes to the block's entry, before any
        // instruction; x87_tails(true) moves the position, ending the run)
        let carried = self.cfg.x87_carry && self.defer.is_none() && start == self.x87_done;
        if carried {
            self.x87_carried.push(start);
            if self.x87_top_stale {
                self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
            }
        } else {
            self.prologue();
            if self.cfg.mmx_lazy {
                // XPERF-MMXLAZY: doubles generated MMX code left stale (X87::st_stale; nothing
                // since the last prologue can have written one): the instruction in the
                // helper, whose crate::x87::exec recomputes them first
                self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::ST_STALE);
                s.b19.push(self.a.cbz_fwd(false, true, X17));
            }
        }
        self.x87_top_stale = false;
        // the stack copies (`Config::x87_vcache`): kept by the forms below, whose stack
        // accesses all go through ld_sti/vc_put; any other form forgets them
        let delta = vc_delta(k);
        self.x87_vc_on = self.cfg.x87_vcache && carried && delta.is_some();
        if !self.x87_vc_on {
            self.x87_vc = 0;
            self.x87_off = 0;
        }
        // registers whose kept exact value the fast path cannot use: one load and a CBNZ not
        // taken for the instruction (usually no register has one)
        let (reads, nr): ([u32; 2], usize) = match k {
            Kind::StF(..)
            | Kind::StI(4, _)
            | Kind::Rndint
            | Kind::Sqrt
            | Kind::Xam
            | Kind::Trig(_) => ([0, 0], 1),
            Kind::Prem(_) => ([0, 1], 2),
            Kind::Arith {
                dst,
                src: ArSrc::St(n),
                ..
            } => ([dst, n], 2),
            Kind::Arith { dst, .. } => ([dst, 0], 1),
            Kind::Com {
                src: ArSrc::St(n), ..
            }
            | Kind::ComI { n, .. } => ([0, n], 2),
            Kind::Com { .. } => ([0, 0], 1),
            _ => ([0, 0], 0),
        };
        // compares use the doubles of kept values (rounding is monotonic: doubles that differ
        // order their exact values the same way; equal or unordered ones with a kept value take
        // the slow path, [`ColdKind::KeptEq`]); FST/FSTP m32/m64 round a kept value themselves
        // ([`ColdKind::StKept`])
        let kept_ok = matches!(k, Kind::Com { .. } | Kind::ComI { .. } | Kind::StF(..));
        // (`Config::x87_kept`: FADD/FSUB/FSUBR/FMUL test after their operands' loads instead)
        let kept_arith = self.cfg.x87_kept
            && self.x87_scr.is_none()
            && matches!(
                k,
                Kind::Arith {
                    kind: 0 | 1 | 4 | 5,
                    ..
                }
            );
        if nr != 0 && !kept_ok && !kept_arith {
            self.no_exact(&reads[..nr], &mut s);
        }
        let kept_regs = (reads, nr as u8);
        if matches!(k, Kind::Com { .. } | Kind::ComI { .. }) {
            self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
            let kept = self.a.cbz_fwd(false, true, X17);
            self.cold_here(&mut s, vec![kept], ColdKind::KeptNan(kept_regs));
        }
        match k {
            Kind::LdF(n) => {
                // quiet NaNs and (DE masked) denormals load as the interpreter loads them:
                // one game's i386 code loaded 0.2 M denormals and 0.1 M NaNs a minute through
                // the helper (x86-emulator.md 10.25)
                let m = mem.unwrap();
                self.ld(n, P, &m);
                self.load_mem_float(n, FA, P, None, &mut s);
                self.push(FA, &mut s);
                self.vc_put(FA, -1);
            }
            Kind::LdI(n) => {
                let m = mem.unwrap();
                self.ld(n, AD, &m);
                if n < 8 {
                    self.a.sxt(AD, AD, n);
                }
                self.a.scvtf(true, true, FA, AD);
                self.a.fmov_to_fp(true, FE, AD);
                self.push(FA, &mut s);
                self.vc_put(FA, -1);
                if n == 8 {
                    // the exact integer, for a later FISTP m64 (P = the new top), kept only
                    // when the double does not hold it (as crate::x87; a 64-bit counter turned
                    // into a float went to the helper for it: games-steam.md). |double| = 2^63
                    // (inexact unless i64::MIN, which keeping does not change) would make
                    // FCVTZS raise the host's IOC (MXCSR.IE): tested on the exponent first.
                    // (a double below 2^53 in magnitude holds every integer: the rest out of
                    // line)
                    self.a.fmov_from_fp(true, X17, FA);
                    self.a.ubfx(true, X17, X17, 52, 11);
                    self.a.cmp_imm(false, X17, 1023 + 53);
                    let big = self.a.bcond_fwd(Cond::Hs);
                    self.cold_here(&mut s, vec![big], ColdKind::FildBig);
                }
            }
            Kind::StF(n, pop) => {
                let m = mem.unwrap();
                self.need(TOP, true, &mut s);
                // a kept value: rounded to the format out of line (code at 64-bit
                // precision stores its results with FSTP m64: 41 K a run through the helper)
                self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                let kept = self.a.cbz_fwd(false, true, X17);
                let kc = s.cold.len();
                self.cold_here(&mut s, vec![kept], ColdKind::StKept(n == 4, 0));
                self.ld_sti(FA, TOP, 0);
                // a quiet NaN is stored as it is (m64) or with its payload's upper bits (m32:
                // FCVT keeps them, crate::x87::to_f32_bits), C1 cleared and no flag raised; a
                // signalling one (IE, quieted) goes to the interpreter
                // (Config::x87_fpcr_free outside the zone: m64 screens P's bits, no FCMP)
                let bits = n == 8 && self.fpcr_free_here();
                let stn = s.cold.len();
                if !bits {
                    self.a.fcmp_s(true, FA, FA);
                    let nan = self.a.bcond_fwd(Cond::Vs);
                    s.cold.push(Cold {
                        at: vec![nan],
                        back: 0,
                        what: ColdKind::StNan(n == 4),
                    });
                }
                if n == 8 {
                    // (a quiet NaN continues here: stored as it is)
                    if bits {
                        self.a.fmov_from_fp(true, P, FA);
                        self.nan_bits(&mut s);
                    } else {
                        s.cold[stn].back = self.a.pos();
                        self.a.fmov_from_fp(true, P, FA);
                    }
                    // UE unmasked: a nonzero value below the double's normal range underflows
                    // (x87 raises #U for a tiny result whether exact or not, and stores
                    // nothing), out of line ([`ColdKind::St64Ue`])
                    let ue = self.a.tbz_fwd(false, CS, 4);
                    self.cold_here(&mut s, vec![ue], ColdKind::St64Ue);
                    self.c1(false);
                    s.cold[kc].what = ColdKind::StKept(false, self.a.pos());
                    self.st(n, P, &m);
                } else {
                    // rounded by RC (directed: from the nearest result, [`Tr::f32_directed`]);
                    // an inexact result raises PE and sets C1 when it rounded up in magnitude
                    // (crate::x87::to_f32_bits). One game's i386 code ran 0.3 M inexact FSTP m32
                    // per second through the helper. An inexact zero or denormal result
                    // also raises UE, an infinity OE (each only while masked, else the
                    // interpreter): values decaying toward zero in double precision and
                    // stored as floats, frame after frame, are a game's pattern.
                    // Screen FA's exponent in integer registers before FCVT S<-D: only doubles
                    // with 897 <= e <= 1149 (2^-126..2^127, which cannot round to a float
                    // denormal/zero or to infinity) or +-0.0 run the fast convert directly;
                    // everything else runs it in [`ColdKind::F32Wide`] with FPSR saved and
                    // restored except for `IXC` so `OFC`/`UFC` cannot leak into guest MXCSR
                    // (`PE` left as the fast path does).
                    self.a.fmov_from_fp(true, P, FA);
                    self.a.ubfx(true, X17, P, 52, 11);
                    self.a.sub_imm(false, X17, X17, 1023 - 126);
                    self.a.cmp_imm(false, X17, 253);
                    let wide = self.a.bcond_fwd(Cond::Hs);
                    let cvt = self.a.pos();
                    self.a.fcvt_sd(FB, FA);
                    self.a.fcvt_ds(FE, FB);
                    self.a.fmov_from_fp(false, P, FB);
                    self.cold_here(&mut s, vec![wide], ColdKind::F32Wide(cvt));
                    self.a.fcmp_s(true, FE, FA);
                    let exact = self.a.bcond_fwd(Cond::Eq);
                    // inexact: PE unmasked takes the interpreter; a directed RC steps the
                    // nearest result one unit toward the exact value when it lies on the
                    // other side (some games run their x87 code under a directed
                    // RC: games-steam.md)
                    s.b14.push(self.a.tbz_fwd(false, CS, 5));
                    self.a.ubfx(false, X17, CS, 10, 2);
                    let dir = self.a.cbz_fwd(false, true, X17);
                    self.cold_here(&mut s, vec![dir], ColdKind::F32Directed);
                    // a zero/denormal (exponent field 0) or infinite (0xff) float: out of line
                    // (UE / OE as well, masked only)
                    self.a.ubfx(false, X17, P, 23, 8);
                    self.a.sub_imm(false, X17, X17, 1);
                    self.a.cmp_imm(false, X17, 0xfe);
                    let edge = self.a.bcond_fwd(Cond::Hs);
                    // (`Config::x87_pe_sticky`, the next instruction replacing C1: with SW.PE
                    // set nothing below changes the state)
                    let mut sticky = None;
                    if self.x87_c1_dead {
                        let full = self.a.tbz_fwd(false, CS, 16 + 5);
                        sticky = Some(self.a.bcond_fwd(Cond::Al));
                        let here = self.a.pos();
                        self.a.fix_tbz(full, here);
                    }
                    self.a.orr_imm(false, CS, CS, SW_PE);
                    self.cold_here(&mut s, vec![edge], ColdKind::F32Edge);
                    self.a.fabs_d(FT, FE);
                    self.a.fabs_d(FU, FA);
                    self.a.fcmp_s(true, FT, FU);
                    self.a.cset(false, X17, Cond::Gt);
                    self.a.bfi(false, CS, X17, 16 + 9, 1);
                    let stored = self.a.bcond_fwd(Cond::Al);
                    let here = self.a.pos();
                    self.a.fix_bcond(exact, here);
                    if !self.x87_c1_dead {
                        self.c1(false);
                    }
                    let here = self.a.pos();
                    self.a.fix_bcond(stored, here);
                    if let Some(p) = sticky {
                        self.a.fix_bcond(p, here);
                    }
                    // (a quiet NaN continues here, its float in P and C1 cleared; a kept value
                    // with its float in P, C1 and PE set)
                    s.cold[stn].back = here;
                    s.cold[kc].what = ColdKind::StKept(true, here);
                    self.st(n, P, &m);
                }
                if pop {
                    self.pop();
                }
            }
            Kind::StI(n, pop) => {
                let m = mem.unwrap();
                self.need(TOP, true, &mut s);
                self.ld_sti(FA, TOP, 0);
                let mut kept = None;
                if n == 8 {
                    // a kept exact value (FILD m64, FLD m80): out of line
                    self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                    let k = self.a.cbz_fwd(false, true, X17);
                    let plain = self.a.pos();
                    kept = Some(s.cold.len());
                    s.cold.push(Cold {
                        at: vec![k],
                        back: 0,
                        what: ColdKind::FistKept(plain),
                    });
                }
                // rounded by RC, in range (else IE: NaN and out-of-range values take the slow
                // path); an inexact result raises PE (PE unmasked: the interpreter) and sets
                // C1 when it rounded up in magnitude (crate::x87::to_int80). FISTP of
                // non-integral values went to the helper.
                self.round_rc(FE, FA);
                // Screen FE's exponent in integer registers before FCVTZS so out-of-range
                // values, infinities and NaNs take the slow path without raising host IOC
                // (MXCSR.IE): n == 8 rejects |FE| >= 2^63 (e >= 1023 + 63, which also keeps
                // 2^63 from saturating to i64::MAX); n == 2 or 4 rejects |FE| >= 2^31
                // (e >= 1023 + 31; -2^31 and -2^63 exactly also take the slow path).
                self.a.fmov_from_fp(true, X17, FE);
                self.a.ubfx(true, X17, X17, 52, 11);
                self.a
                    .cmp_imm(false, X17, if n == 8 { 1023 + 63 } else { 1023 + 31 });
                s.b19.push(self.a.bcond_fwd(Cond::Hs));
                self.a.fcvt_i64(true, true, P, FE);
                if n != 8 {
                    let k = self.a.code.len() - 1;
                    self.a.code[k] &= !0x8000_0000;
                }
                self.a.scvtf(n == 8, true, FT, P);
                self.a.fcmp_s(true, FT, FE);
                s.b19.push(self.a.bcond_fwd(Cond::Ne));
                self.c1(false);
                self.a.fcmp_s(true, FE, FA);
                let exact = self.a.bcond_fwd(Cond::Eq);
                s.b14.push(self.a.tbz_fwd(false, CS, 5));
                self.a.orr_imm(false, CS, CS, SW_PE);
                self.a.fabs_d(FT, FE);
                self.a.fabs_d(FU, FA);
                self.a.fcmp_s(true, FT, FU);
                self.a.cset(false, X17, Cond::Gt);
                self.a.bfi(false, CS, X17, 16 + 9, 1);
                let here = self.a.pos();
                self.a.fix_bcond(exact, here);
                // (a kept integer's store: P and C1 set out of line; the store stays inline,
                // where a guest fault maps to this instruction)
                if let Some(k) = kept {
                    s.cold[k].back = here;
                }
                self.st(n, P, &m);
                if pop {
                    self.pop();
                }
            }
            Kind::LdSt(n) => {
                self.phys(AD, n);
                self.need(AD, true, &mut s);
                self.ld_sti(FA, AD, n);
                self.push(FA, &mut s);
                self.vc_put(FA, -1);
                // a kept exact value travels (crate::x87: FLD ST(i) copies the 80 bits); TOP
                // still holds the old top, so ST(i)'s register is TOP + i
                self.phys(TOP, n);
                self.copy_exact(P, TOP, &mut s);
            }
            Kind::StSt(n, pop) => {
                self.need(TOP, true, &mut s);
                // any kept value: the whole move out of line ([`ColdKind::StStKept`]: a kept
                // value moves exactly, a signalling NaN, always a kept value, is quieted with IE
                // by the interpreter); so no register here holds a signalling NaN, whose FCMP
                // would raise the host's IOC (MXCSR.IE; emu-3 delta review)
                self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                let kept = self.a.cbz_fwd(false, true, X17);
                let kc = s.cold.len();
                s.cold.push(Cold {
                    at: vec![kept],
                    back: 0,
                    what: ColdKind::StStKept(n, pop, 0),
                });
                self.ld_sti(FA, TOP, 0);
                if n & 7 != 0 && self.fpcr_free_here() {
                    // (Config::x87_fpcr_free outside the zone: P's bits, no FCMP; P is free
                    // until the destination's index below)
                    self.a.fmov_from_fp(true, P, FA);
                    self.nan_bits(&mut s);
                } else if n & 7 != 0 {
                    // quiet NaNs move as they are (crate::x87::store_f64); FST/FSTP ST(0) (which
                    // may pop a NaN) needs no test at all
                    self.a.fcmp_s(true, FA, FA);
                    let nan = self.a.bcond_fwd(Cond::Vs);
                    let back = self.a.pos();
                    s.cold.push(Cold {
                        at: vec![nan],
                        back,
                        what: ColdKind::StNan(false),
                    });
                }
                self.phys(P, n);
                self.st_st(FA, P);
                self.set_tag(P, true);
                self.c1(false);
                if pop {
                    self.pop();
                }
                s.cold[kc].what = ColdKind::StStKept(n, pop, self.a.pos());
                // (after the kept path's join: FA is ST(0)'s double on both)
                self.vc_put(FA, n as i32);
            }
            Kind::Fxch(n) => {
                self.phys(P, n);
                self.need(TOP, true, &mut s);
                self.need(P, true, &mut s);
                self.ld_sti(FA, TOP, 0);
                self.ld_sti(FB, P, n);
                self.st_st(FB, TOP);
                self.st_st(FA, P);
                self.vc_put(FB, 0);
                self.vc_put(FA, n as i32);
                // the kept exact values travel with the registers (crate::x87::fxch)
                self.swap_exact(TOP, P, &mut s);
                self.c1(false);
            }
            Kind::Sign(neg) => {
                self.need(TOP, true, &mut s);
                // a kept 80-bit value changes its sign word too (crate::x87: FCHS/FABS of the
                // 80 bits); a kept FILD m64 integer: the interpreter
                self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                let kept = self.a.cbz_fwd(false, true, X17);
                self.cold_here(&mut s, vec![kept], ColdKind::SignExact(neg));
                self.ld_sti(FA, TOP, 0);
                if neg {
                    self.a.fneg_d(FA, FA);
                } else {
                    self.a.fabs_d(FA, FA);
                }
                self.st_st(FA, TOP);
                self.vc_put(FA, 0);
                self.c1(false);
            }
            Kind::Const(one) => {
                self.a
                    .mov_imm(true, X17, if one { 1f64.to_bits() } else { 0 });
                self.a.fmov_to_fp(true, FA, X17);
                self.push(FA, &mut s);
                self.vc_put(FA, -1);
            }
            Kind::Arith {
                kind,
                dst,
                src,
                pop,
            } => {
                // b first: a memory operand is read before any state changes
                match src {
                    ArSrc::Mem(n) => {
                        let m = mem.unwrap();
                        self.ld(n, P, &m);
                        self.load_mem_float(n, FB, P, Some(dst), &mut s);
                    }
                    ArSrc::MemI(n) => {
                        // one game: 1.2 K FIDIV m32 per 30 s through the helper
                        let m = mem.unwrap();
                        self.ld(n, P, &m);
                        self.a.sxt(P, P, n);
                        self.a.scvtf(true, true, FB, P);
                    }
                    ArSrc::St(n) => {
                        self.phys(P, n);
                        self.need(P, true, &mut s);
                        self.ld_sti(FB, P, n);
                    }
                }
                self.phys(P, dst);
                self.need(P, true, &mut s);
                self.ld_sti(FA, P, dst);
                let kept = kept_arith.then(|| {
                    self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                    let at = self.a.cbz_fwd(false, true, X17);
                    let n = match src {
                        ArSrc::St(n) => Some(n),
                        _ => None,
                    };
                    self.cold_here(&mut s, vec![at], ColdKind::KeptArith(kind, dst, n, 0));
                    s.cold.len() - 1
                });
                self.arith(kind, dst, &mut s);
                if let Some(c) = kept {
                    let here = self.a.pos();
                    if let ColdKind::KeptArith(.., end) = &mut s.cold[c].what {
                        *end = here;
                    }
                }
                self.st_st(FR, P);
                self.vc_put(FR, dst as i32);
                // (no exact value is kept for the destination: checked at the start)
                if pop {
                    self.pop();
                }
            }
            Kind::Com { src, pops, quiet } => {
                // as crate::x87::compare: C3/C2/C0 = 000 (>), 001 (<), 100 (=), 111
                // (unordered), C1 cleared; an unordered FCOM raises IE (masked only, else the
                // interpreter), FUCOM only for signalling NaNs (the interpreter). One game's i386
                // code ran ~1 M x87 compares per second through the helper, another's
                // compares of NaNs 0.1 M a minute.
                match src {
                    ArSrc::Mem(n) => {
                        let m = mem.unwrap();
                        self.ld(n, P, &m);
                        self.load_mem_float(n, FB, P, Some(0), &mut s);
                    }
                    ArSrc::MemI(n) => {
                        // one game: 1.2 K FIDIV m32 per 30 s through the helper
                        let m = mem.unwrap();
                        self.ld(n, P, &m);
                        self.a.sxt(P, P, n);
                        self.a.scvtf(true, true, FB, P);
                    }
                    ArSrc::St(n) => {
                        self.phys(P, n);
                        self.need(P, true, &mut s);
                        self.ld_sti(FB, P, n);
                    }
                }
                if pops == 2 {
                    // FCOMPP also pops ST(1): it must be valid (checked above) as ST(0) is
                    self.phys(P, 1);
                    self.need(P, true, &mut s);
                }
                self.need(TOP, true, &mut s);
                self.ld_sti(FA, TOP, 0);
                self.a.fcmp_s(true, FA, FB);
                // unordered: out of line, back before the pops
                let unordered = self.a.bcond_fwd(Cond::Vs);
                let un = s.cold.len();
                s.cold.push(Cold {
                    at: vec![unordered],
                    back: 0,
                    what: ColdKind::ComUn(quiet, kept_regs),
                });
                // equal: a kept value decides (out of line; NZCV kept)
                let eq = self.a.bcond_fwd(Cond::Eq);
                self.cold_here(&mut s, vec![eq], ColdKind::KeptEq(kept_regs));
                self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
                self.a.and(false, CS, CS, X17);
                self.a.cset(false, X17, Cond::Mi);
                self.a.bfi(false, CS, X17, 16 + 8, 1);
                self.a.cset(false, X17, Cond::Eq);
                self.a.bfi(false, CS, X17, 16 + 14, 1);
                s.cold[un].back = self.a.pos();
                for _ in 0..pops {
                    self.pop();
                }
            }
            Kind::ComI { n, pop, quiet } => fcmp_at = Some(self.comi(n, pop, quiet, &mut s)),
            Kind::LdE => {
                // 80-bit local variables (one program: 64 K FLD m80 per run)
                let m = mem.unwrap();
                let m2 = Mem {
                    disp: m.disp + 8,
                    ..m
                };
                self.ld(8, P, &m);
                self.ld(2, AD, &m2);
                self.ext80_double(&mut s);
                self.a.fmov_to_fp(true, FA, P);
                self.push(FA, &mut s);
                // a value the double only approximates (significand bits below the double's):
                // kept exactly for FSTP m80 and FISTP m64 (crate::x87's shadow; one program: 5.4 K
                // per run through the helper)
                self.a.fmov_from_fp(true, AD, FE);
                self.a.tst_imm(true, AD, 0x7ff);
                let exact = self.a.bcond_fwd(Cond::Eq);
                self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
                self.a.str_reg(8, AD, X17, P, true);
                self.a.fmov_from_fp(false, AD, FT);
                self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_SE);
                self.a.str_reg(2, AD, X17, P, true);
                self.exact_mask(P, 1, true);
                let here = self.a.pos();
                self.a.fix_bcond(exact, here);
            }
            Kind::StE => {
                let m = mem.unwrap();
                let m2 = Mem {
                    disp: m.disp + 8,
                    ..m
                };
                self.need(TOP, true, &mut s);
                // an exact 80-bit value kept by FLD m80 (a copy of an 80-bit variable): stored as
                // loaded while the register still holds its rounding (crate::x87::shadow_of_st0);
                // an exact FILD m64 integer: the interpreter
                self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                self.a.lsrv(false, X17, X17, TOP);
                s.b14.push(self.a.tbz_fwd(true, X17, 8));
                let plain = self.a.tbz_fwd(false, X17, 0);
                self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
                self.a.ldr_reg(8, P, X17, TOP, true);
                self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_SE);
                self.a.ldr_reg(2, AD, X17, TOP, true);
                self.ext80_double(&mut s);
                self.ld_st(FA, TOP);
                self.a.fmov_from_fp(true, AD, FA);
                self.a.cmp(true, P, AD);
                s.b19.push(self.a.bcond_fwd(Cond::Ne));
                self.a.fmov_from_fp(false, P, FT);
                self.st(2, P, &m2);
                self.a.fmov_from_fp(true, P, FE);
                self.st(8, P, &m);
                let stored = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_tbz(plain, here);
                self.ld_st(FA, TOP);
                self.a.fmov_from_fp(true, P, FA);
                // sign/exponent word first (P), then the mantissa: the address computation may
                // use AD and X17
                self.a.ubfx(true, X17, P, 52, 11);
                let zero = self.a.cbz_fwd(false, false, X17);
                self.a.cmp_imm(false, X17, 0x7ff);
                s.b19.push(self.a.bcond_fwd(Cond::Eq));
                for k in [4095, 4095, 4095, 3075] {
                    self.a.add_imm(false, X17, X17, k);
                }
                let sign = self.a.bcond_fwd(Cond::Al);
                let here = self.a.pos();
                self.a.fix_bcond(zero, here);
                // a double denormal is a normal extended value: the interpreter
                self.a.lsl_imm(true, AD, P, 1);
                s.b19.push(self.a.cbz_fwd(true, true, AD));
                let here = self.a.pos();
                self.a.fix_bcond(sign, here);
                self.a.lsr_imm(true, AD, P, 63);
                self.a.orr_lsl(false, P, X17, AD, 15);
                self.st(2, P, &m2);
                // mantissa: the fraction below the explicit integer bit (set unless zero)
                self.a.fmov_from_fp(true, P, FA);
                self.a.ubfx(true, X17, P, 52, 11);
                self.a.lsl_imm(true, P, P, 12);
                self.a.lsr_imm(true, P, P, 1);
                self.a.cmp_imm(false, X17, 0);
                self.a.mov_imm(true, AD, 1 << 63);
                self.a.csel(true, AD, AD, ZR, Cond::Ne);
                self.a.orr(true, P, P, AD);
                self.st(8, P, &m);
                let here = self.a.pos();
                self.a.fix_bcond(stored, here);
                self.c1(false);
                self.pop();
            }
            Kind::Rndint => {
                self.need(TOP, true, &mut s);
                self.ld_st(FA, TOP);
                self.a.fcmp_s(true, FA, FA);
                s.b19.push(self.a.bcond_fwd(Cond::Vs));
                self.round_rc(FE, FA);
                self.c1(false);
                self.a.fcmp_s(true, FE, FA);
                let exact = self.a.bcond_fwd(Cond::Eq);
                s.b14.push(self.a.tbz_fwd(false, CS, 5));
                self.a.orr_imm(false, CS, CS, SW_PE);
                self.a.fabs_d(FT, FE);
                self.a.fabs_d(FU, FA);
                self.a.fcmp_s(true, FT, FU);
                self.a.cset(false, X17, Cond::Gt);
                self.a.bfi(false, CS, X17, 16 + 9, 1);
                let here = self.a.pos();
                self.a.fix_bcond(exact, here);
                self.st_st(FE, TOP);
            }
            Kind::Xam => {
                // as crate::x87::fxam: empty C3|C0, NaN C0, infinity C2|C0, zero C3, else
                // (normal; double denormals are normal extended values) C2; C1 = the sign
                // of the register's value (also when empty); a kept value: the interpreter
                self.ld_st(FA, TOP);
                self.a.fmov_from_fp(true, P, FA);
                self.a.lsr_imm(true, P, P, 63);
                let mut done19 = Vec::new();
                self.a.lsrv(false, X17, TAGS, TOP);
                self.a.mov_imm(false, AD, 0x4100);
                let empty = self.a.tbz_fwd(false, X17, 0);
                self.a.mov_imm(false, AD, 0x0100);
                self.a.fcmp_s(true, FA, FA);
                done19.push(self.a.bcond_fwd(Cond::Vs));
                self.a.mov_imm(false, AD, 0x0500);
                self.a.fabs_d(FT, FA);
                self.a.mov_imm(true, X17, f64::INFINITY.to_bits());
                self.a.fmov_to_fp(true, FU, X17);
                self.a.fcmp_s(true, FT, FU);
                done19.push(self.a.bcond_fwd(Cond::Eq));
                self.a.mov_imm(false, AD, 0x4000);
                self.a.fcmp_zero(true, FA);
                done19.push(self.a.bcond_fwd(Cond::Eq));
                self.a.mov_imm(false, AD, 0x0400);
                let here = self.a.pos();
                self.a.fix_tbz(empty, here);
                for p in done19 {
                    self.a.fix_bcond(p, here);
                }
                self.a.orr_lsl(false, AD, AD, P, 9);
                self.a.lsl_imm(false, AD, AD, 16);
                self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
                self.a.and(false, CS, CS, X17);
                self.a.orr(false, CS, CS, AD);
            }
            Kind::Prem(ieee) => {
                self.need(TOP, true, &mut s);
                self.phys(P, 1);
                self.need(P, true, &mut s);
                self.ld_st(FA, TOP);
                self.ld_st(FB, P);
                self.prem(ieee, &mut s);
                self.st_st(FR, TOP);
            }
            Kind::Trig(op) => self.trig(op, &mut s),
            Kind::Sqrt => {
                self.need(TOP, true, &mut s);
                self.ld_st(FA, TOP);
                // finite and >= 2^-900 (negative, zero, tiny, NaN: the interpreter); the
                // infinity by its exponent field (x - x would raise the host's IOC, MXCSR.IE)
                self.a.fmov_from_fp(true, X17, FA);
                self.a.ubfx(true, X17, X17, 52, 11);
                self.a.cmp_imm(false, X17, 0x7ff);
                s.b19.push(self.a.bcond_fwd(Cond::Eq));
                self.a.mov_imm(true, X17, SMALL_BITS);
                self.a.fmov_to_fp(true, FT, X17);
                self.a.fcmp_s(true, FA, FT);
                s.b19.push(self.a.bcond_fwd(Cond::Lt));
                self.a.fsqrt_s(true, FR, FA);
                // residual a - r*r: PE when inexact, C1 when r was rounded up
                self.a.fmsub_d(FE, FR, FR, FA);
                self.round24(&mut s);
                self.directed(0, None, &mut s);
                self.c1(false);
                self.a.fcmp_zero(true, FE);
                let exact = self.a.bcond_fwd(Cond::Eq);
                // (`Config::x87_kept`: 64-bit precision out of line, as FDIV's)
                let pc64 = (self.cfg.x87_kept && !self.cfg.x87_reduced).then(|| {
                    let at = self.a.tbz_fwd(true, CS, 8);
                    s.cold.push(Cold {
                        at: vec![at],
                        back: 0,
                        what: ColdKind::Pc64(8, 0, FA, FA),
                    });
                    s.b14.push(self.a.tbz_fwd(false, CS, 5));
                    s.cold.len() - 1
                });
                if pc64.is_none() {
                    self.inexact_checks(&mut s);
                }
                self.a.orr_imm(false, CS, CS, SW_PE);
                self.a.cset(false, X17, Cond::Mi);
                self.a.bfi(false, CS, X17, 16 + 9, 1);
                let here = self.a.pos();
                self.a.fix_bcond(exact, here);
                if let Some(c) = pc64 {
                    s.cold[c].back = here;
                }
                self.st_st(FR, TOP);
            }
        }
        // (the loads whose push is their last step: P is the new top)
        if self.cfg.x87_carry && matches!(k, Kind::LdF(_) | Kind::Const(_)) {
            self.a.mov(false, TOP, P);
            self.x87_top_stale = false;
        }
        self.epilogue();
        // the slow path and the cold cases out of line ([`Tr::x87_tails`]): the fast path falls
        // through into the next instruction. What the helper path leaves is assumed here.
        let done = self.a.pos();
        self.x87_done = done;
        if self.x87_vc_on {
            self.x87_off = (self.x87_off as i32 + delta.unwrap_or(0)).rem_euclid(8) as u8;
        } else {
            self.x87_vc = 0;
        }
        self.x87_tail.push(Tail {
            addr,
            inst: *i,
            b19: s.b19,
            b14: s.b14,
            cold: s.cold,
            done,
            start,
            vc: self.x87_vc,
            off: self.x87_off,
            scr: self.x87_scr.is_some().then_some(self.x87_scr_done.len()),
            nz_fcmp: fcomi && fcmp_at.is_some(),
            dead: self.flags_dead_in,
        });
        debug_assert_eq!(
            x87_keeps_known(i),
            !matches!(k, Kind::ComI { .. }),
            "x87_keeps_known and Kind::ComI must agree"
        );
        self.known = if x87_keeps_known(i) { known0 } else { None };
        if fcomi && let Some(f) = fcmp_at {
            // (NZCV is the FCMP's from it to here: no word in between sets flags; the cold
            // cases compare again or leave an equivalent CMP, the helper path rebuilds it)
            debug_assert!(
                self.a.code[f / 4 + 1..done / 4]
                    .iter()
                    .all(|&w| !super::super::statemap::effects(w).nzcv),
                "an FCOMI's fast path sets flags after its FCMP"
            );
            self.known = Some((MATERIALIZED, 0));
            self.nzcv = Some(NZ_FCMP);
        } else if fcomi && matches!(known0, Some((MATERIALIZED, _))) {
            // (ComI only: every other kind already kept known0; ComI sets fcmp_at unconditionally)
            self.known = known0;
        }
        self.hi_zero = 0;
        self.yc.forget();
        true
    }

    /// A cold case entered by the branches `at` that continues right here.
    fn cold_here(&mut self, s: &mut Slow, at: Vec<usize>, what: ColdKind) {
        let back = self.a.pos();
        s.cold.push(Cold { at, back, what });
    }

    /// Emit the pending x87 tails (cold cases, slow paths). At the block's end (`inline`
    /// false), or in the middle of the code (`inline`: behind a branch over them, the
    /// fall-through's translation-time state kept) before the farthest branch between an
    /// instruction and its tail could exceed TBZ/TBNZ's 32 KB ([`Tr::x87_tails_if_far`]).
    pub(super) fn x87_tails(&mut self, inline: bool) {
        if self.x87_tail.is_empty() {
            return;
        }
        // (AVXQ_DEFER: on the main path; a tail runs at its own x87 instruction, where the pool
        // holds other values, so its helper call must find nothing unstored)
        if inline {
            self.yflush();
            // (Config::ywb: the tails' helpers clobber the pool; the record before them is done)
            if self.cfg.ywb {
                self.state_point();
            }
        }
        let kept = (self.known, self.hi_zero, self.yc);
        // (each tail runs as from its own x87 instruction, so a pending flags record of a later
        // producer is set aside, as Tr::div_tails does: a tail's helper call wrote it there,
        // and the main path then went on with neither the record nor the pending one)
        let f2 = self.f2.take();
        let fop_stale = std::mem::take(&mut self.fop_stale);
        let dead_saved = self.flags_dead_in;
        let over = inline.then(|| self.a.bcond_fwd(Cond::Al));
        for t in std::mem::take(&mut self.x87_tail) {
            let from = self.a.pos();
            let max = tail_max(&t.cold);
            let mut s = Slow {
                b19: t.b19,
                b14: t.b14,
                cold: Vec::new(),
            };
            self.cold(t.cold, &mut s);
            let slow = self.a.pos();
            for p in s.b19 {
                self.a.fix_bcond(p, slow);
            }
            for p in s.b14 {
                self.a.fix_tbz(p, slow);
            }
            if let Some(r) = t.scr {
                // (a first pass: the rollback, patched by Tr::x87_run_replays)
                let at = self.a.pos();
                self.a.e(0x1400_0000);
                self.x87_scr_slow.push((at, r));
                self.x87_spans.push((t.start, from, at + 4));
                continue;
            }
            self.flags_dead_in = t.dead;
            self.helper_inst(t.addr, &t.inst);
            if self.x87_carried.contains(&t.done) {
                self.prologue();
                for slot in 0..8u8 {
                    if t.vc >> slot & 1 != 0 {
                        self.phys(P, (slot as u32).wrapping_sub(t.off as u32) & 7);
                        self.ld_st(24 + slot as V, P);
                    }
                }
            }
            if t.nz_fcmp {
                self.nzcv_of_comi();
            }
            let at = self.a.pos();
            self.a.b(at, t.done);
            debug_assert!(at + 4 - from <= max, "x87 tail of {} bytes", at + 4 - from);
            self.x87_spans.push((t.start, from, at + 4));
        }
        if let Some(p) = over {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            (self.known, self.hi_zero, self.yc) = kept;
        }
        self.f2 = f2;
        self.fop_stale = fop_stale;
        self.flags_dead_in = dead_saved;
    }

    /// [`Tr::x87_tails`] in the middle of the code when they are about to fall out of reach:
    /// the oldest pending instruction's span plus a bound on the pending tails' bytes
    /// ([`TAIL_MAX`] or [`TAIL_MAX_KEPT`] each) past 24 KB (8 KB left for the next instruction, its tail and the
    /// branch over; an out-of-reach fixup would abort in `Asm::fix_tbz`, never miscompile).
    pub(super) fn x87_tails_if_far(&mut self) {
        if let Some(t) = self.x87_tail.first()
            && self.a.pos() - t.start
                + self
                    .x87_tail
                    .iter()
                    .map(|t| tail_max(&t.cold))
                    .sum::<usize>()
                > 24 << 10
        {
            self.x87_tails(true);
        }
    }

    /// P (significand) and AD (sign/exponent) of an 80-bit value -> P = the double's bits,
    /// rounded to nearest-even (crate::x87::ext80_to_f64), for normal values in the double
    /// exponent range and zeros; anything else takes the slow path. FE and FT keep the
    /// significand and the sign/exponent word.
    fn ext80_double(&mut self, s: &mut Slow) {
        self.a.fmov_to_fp(true, FE, P);
        self.a.fmov_to_fp(false, FT, AD);
        let zero = self.a.cbz_fwd(true, false, P);
        s.b14.push(self.a.tbz_fwd(false, P, 63));
        self.a.and_imm(false, X17, AD, 0x7fff);
        // the exponent bias difference 16383 - 1023 (beyond a 12-bit immediate)
        for k in [4095, 4095, 4095, 3075] {
            self.a.sub_imm(false, X17, X17, k);
        }
        self.a.cmp_imm(false, X17, 1);
        s.b19.push(self.a.bcond_fwd(Cond::Lt));
        self.a.cmp_imm(false, X17, 2046);
        s.b19.push(self.a.bcond_fwd(Cond::Gt));
        // the 64-bit significand rounded to 53 bits, nearest-even (crate::x87::compose):
        // + 0x3ff + the kept bit's parity, then >> 11. Rounding up to the next power of two
        // carries out of 64 bits (the integer bit is set): the significand 2^63 with the
        // exponent one higher (still in range, else the interpreter)
        self.a.ubfx(true, AD, P, 11, 1);
        self.a.add_imm(true, AD, AD, 0x3ff);
        self.a.adds(true, P, P, AD);
        let no_carry = self.a.bcond_fwd(Cond::Lo);
        self.a.mov_imm(true, P, 1 << 63);
        self.a.add_imm(false, X17, X17, 1);
        self.a.cmp_imm(false, X17, 2046);
        s.b19.push(self.a.bcond_fwd(Cond::Gt));
        let here = self.a.pos();
        self.a.fix_bcond(no_carry, here);
        self.a.lsr_imm(true, P, P, 11);
        // P holds the integer bit (2^52): exponent - 1 above it
        self.a.sub_imm(false, X17, X17, 1);
        self.a.add_lsl(true, P, P, X17, 52);
        self.a.fmov_from_fp(false, AD, FT);
        let build = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(zero, here);
        // a zero needs a zero exponent (else a pseudo-denormal: the interpreter)
        self.a.tst_imm(false, AD, 0x7fff);
        s.b19.push(self.a.bcond_fwd(Cond::Ne));
        let here = self.a.pos();
        self.a.fix_bcond(build, here);
        self.a.ubfx(false, X17, AD, 15, 1);
        self.a.orr_lsl(true, P, P, X17, 63);
    }

    /// FISTP m64 of ST(0) (FA) holding an exact 80-bit value (FLD m80): while the register
    /// still holds its rounding, an integral value that fits is stored exactly, whatever RC
    /// (no flag, C1 cleared: crate::x87::to_int80 of an integer). Returns the B to the end
    /// (stored); any other value takes the slow path (the interpreter rounds the exact value).
    fn fistp_ext80(&mut self, s: &mut Slow) -> usize {
        self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
        self.a.ldr_reg(8, P, X17, TOP, true);
        self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_SE);
        self.a.ldr_reg(2, AD, X17, TOP, true);
        self.ext80_double(s);
        self.a.fmov_from_fp(true, AD, FA);
        self.a.cmp(true, P, AD);
        s.b19.push(self.a.bcond_fwd(Cond::Ne));
        // shift s = 16383 + 63 - exponent in 0..=63 (else not an integer that fits)
        self.a.fmov_from_fp(false, AD, FT);
        self.a.and_imm(false, AD, AD, 0x7fff);
        self.a.mov_imm(false, P, 16383 + 63);
        self.a.sub(false, P, P, AD);
        self.a.cmp_imm(false, P, 63);
        let range = self.a.bcond_fwd(Cond::Hi);
        // integral: no bits below the shift
        self.a.fmov_from_fp(true, X17, FE);
        self.a.lsrv(true, AD, X17, P);
        self.a.lslv(true, P, AD, P);
        self.a.cmp(true, P, X17);
        let frac = self.a.bcond_fwd(Cond::Ne);
        // AD = magnitude; in range: < 2^63, or 2^63 when negative
        self.a.fmov_from_fp(false, X17, FT);
        let neg = self.a.tbz_fwd(true, X17, 15);
        let big = self.a.tbz_fwd(true, AD, 63);
        self.a.mov(true, P, AD);
        let store = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_tbz(neg, here);
        self.a.mov_imm(true, X17, 1 << 63);
        self.a.cmp(true, AD, X17);
        let neg_big = self.a.bcond_fwd(Cond::Hi);
        self.a.sub(true, P, ZR, AD);
        let here = self.a.pos();
        self.a.fix_bcond(store, here);
        self.c1(false);
        let done = self.a.bcond_fwd(Cond::Al);
        // not such an integer: the slow path
        let here = self.a.pos();
        self.a.fix_bcond(range, here);
        self.a.fix_bcond(frac, here);
        self.a.fix_tbz(big, here);
        self.a.fix_bcond(neg_big, here);
        s.b19.push(self.a.bcond_fwd(Cond::Al));
        done
    }

    /// Load the control/status word, TOP and tags. No control-word condition here: loads,
    /// moves, compares and m64 stores do not depend on it; the rounding forms check what they
    /// need where their result is inexact ([`Tr::inexact_checks`]: PE unmasked, 64-bit
    /// precision) and round by RC themselves ([`Tr::directed`], [`Tr::f32_directed`],
    /// [`Tr::round_rc`]); unmasked IE/ZE/DE/OE/UE cases take the helper where they arise
    /// (some runtimes unmask IE/ZE/OE, control word 0x1332). Direct3D 9 sets 24-bit
    /// precision (0x007f) unless the device is created with D3DCREATE_FPU_PRESERVE
    /// ([`Tr::round24`]); one game ran 880 M x87 instructions a run through the
    /// helper because the old prologue required round-to-nearest (games-steam.md).
    fn prologue(&mut self) {
        self.a.ldr_uoff(4, CS, ST, off::X87_CW_SW);
        self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
        self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
    }

    /// On an inexact result's path: under 64-bit precision control (the double is not the
    /// x87's result; also the reserved PC = 01) or with PE unmasked, the slow path (a directed
    /// step taken before is discarded with the rest). Scratch: none.
    /// With `Config::x87_reduced` 64-bit precision computes as 53-bit precision: only PE.
    fn inexact_checks(&mut self, s: &mut Slow) {
        if !self.cfg.x87_reduced {
            s.b14.push(self.a.tbz_fwd(true, CS, 8));
        }
        s.b14.push(self.a.tbz_fwd(false, CS, 5));
    }

    /// Directed rounding control (RC != 0) for an arithmetic result: FR is the result rounded
    /// to nearest at the precision control (53 or 24 bits) and FE's sign that of the error
    /// (exact - FR; zero when exact). As crate::x87::f80::round: the nearest result is
    /// stepped one unit (2^29 in the double's bits under 24-bit precision) toward the exact
    /// value when the rounding direction says so; FE then gets the new error's sign (the
    /// result's own sign when its magnitude went down, the opposite when up) for C1. A step
    /// to infinity or into the double's subnormal range takes the slow path (the
    /// interpreter's exponent range is the extended one). `sum`: the operands (x, y as added)
    /// of FADD/FSUB, whose exact zero result of operands not both +0 is -0 under RC = down.
    /// Scratch AD, X17, P (P = ST(`dst`)'s physical register again at the end). On the
    /// round-to-nearest path a UBFX and a CBNZ not taken; the rest out of line.
    fn directed(&mut self, dst: u32, sum: Option<(V, V)>, s: &mut Slow) {
        self.a.ubfx(false, X17, CS, 10, 2);
        let rc = self.a.cbz_fwd(false, true, X17);
        self.cold_here(s, vec![rc], ColdKind::Directed(dst, sum));
    }

    /// [`Tr::directed`]'s out-of-line part (RC in X17); ends where it continues.
    fn directed_cold(&mut self, dst: u32, sum: Option<(V, V)>, s: &mut Slow) {
        let mut done = Vec::new();
        if let Some((x, y)) = sum {
            self.a.cmp_imm(false, X17, 1);
            let not_down = self.a.bcond_fwd(Cond::Ne);
            self.a.fcmp_zero(true, FR);
            let nonzero = self.a.bcond_fwd(Cond::Ne);
            self.a.fmov_from_fp(true, AD, x);
            self.a.fmov_from_fp(true, X17, y);
            self.a.orr(true, AD, AD, X17);
            done.push(self.a.cbz_fwd(true, false, AD));
            self.a.mov_imm(true, X17, 1 << 63);
            self.a.fmov_to_fp(true, FR, X17);
            done.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(not_down, here);
            self.a.fix_bcond(nonzero, here);
            // (X17 still holds RC on both branches here)
        }
        self.a.fcmp_zero(true, FE);
        done.push(self.a.bcond_fwd(Cond::Eq));
        // P = one unit at the precision
        self.a.mov_imm(false, P, 1);
        self.a.tst_imm(false, CS, 0x300);
        let wide = self.a.bcond_fwd(Cond::Ne);
        self.a.mov_imm(true, P, 1 << 29);
        let here = self.a.pos();
        self.a.fix_bcond(wide, here);
        self.a.fmov_from_fp(true, AD, FR);
        // RC = toward zero: a step when the exact value is nearer zero (error and result of
        // opposite signs), always down in magnitude
        self.a.cmp_imm(false, X17, 3);
        let not_chop = self.a.bcond_fwd(Cond::Ne);
        let chop_neg = self.a.tbz_fwd(true, AD, 63);
        self.a.fcmp_zero(true, FE);
        done.push(self.a.bcond_fwd(Cond::Ge));
        let mut mag_down = vec![self.a.bcond_fwd(Cond::Al)];
        let here = self.a.pos();
        self.a.fix_tbz(chop_neg, here);
        self.a.fcmp_zero(true, FE);
        done.push(self.a.bcond_fwd(Cond::Le));
        mag_down.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(not_chop, here);
        // RC = down: a step toward -inf when the exact value is below; up: toward +inf when
        // above
        self.a.cmp_imm(false, X17, 1);
        let up = self.a.bcond_fwd(Cond::Ne);
        self.a.fcmp_zero(true, FE);
        done.push(self.a.bcond_fwd(Cond::Ge));
        // toward -inf: down in magnitude for a positive result
        mag_down.push(self.a.tbz_fwd(false, AD, 63));
        let mut mag_up = vec![self.a.bcond_fwd(Cond::Al)];
        let here = self.a.pos();
        self.a.fix_bcond(up, here);
        self.a.fcmp_zero(true, FE);
        done.push(self.a.bcond_fwd(Cond::Le));
        // toward +inf: up in magnitude for a positive result
        mag_up.push(self.a.tbz_fwd(false, AD, 63));
        mag_down.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        for p in mag_up {
            self.a.fix_any(p, here);
        }
        self.a.add(true, AD, AD, P);
        self.a.mov_imm(false, P, 1);
        let stepped = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for p in mag_down {
            self.a.fix_any(p, here);
        }
        self.a.sub(true, AD, AD, P);
        self.a.mov_imm(false, P, 0);
        let here = self.a.pos();
        self.a.fix_bcond(stepped, here);
        // into the subnormal range or to infinity: the slow path
        self.a.ubfx(true, X17, AD, 52, 11);
        s.b19.push(self.a.cbz_fwd(false, false, X17));
        self.a.cmp_imm(false, X17, 0x7ff);
        s.b19.push(self.a.bcond_fwd(Cond::Eq));
        self.a.fmov_to_fp(true, FR, AD);
        self.a.fmov_d(FE, FR);
        let down = self.a.cbz_fwd(false, false, P);
        self.a.fneg_d(FE, FR);
        let here = self.a.pos();
        self.a.fix_bcond(down, here);
        let here = self.a.pos();
        for p in done {
            self.a.fix_any(p, here);
        }
        // (P held the unit on most of these paths)
        self.phys(P, dst);
    }

    /// FST m32 under a directed RC: P (32-bit) holds the float rounded to nearest, FE its
    /// double, FA the exact value, the result inexact. As crate::x87::to_f32_bits: the float
    /// is stepped one unit toward the exact value when the rounding direction says so (the
    /// bits +-1, which also crosses into and out of the subnormal range and from the
    /// largest float to infinity), FE recomputed. A nearest result that overflowed takes the
    /// slow path (rounding it back to the largest float under a directed RC overflows or
    /// not by the unbounded result). Out of line, RC in X17. Scratch AD, X17, FB.
    fn f32_directed(&mut self, s: &mut Slow) {
        self.a.ubfx(false, AD, P, 23, 8);
        self.a.cmp_imm(false, AD, 0xff);
        s.b19.push(self.a.bcond_fwd(Cond::Eq));
        let mut done = Vec::new();
        // AD = below: the exact value is below the nearest float
        self.a.fcmp_s(true, FA, FE);
        self.a.cset(false, AD, Cond::Mi);
        self.a.cmp_imm(false, X17, 2);
        let not_up = self.a.bcond_fwd(Cond::Ne);
        // up: a step when above (toward +inf)
        done.push(self.a.cbz_fwd(false, true, AD));
        let toward_pinf = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(not_up, here);
        self.a.cmp_imm(false, X17, 1);
        let chop = self.a.bcond_fwd(Cond::Ne);
        // down: a step when below (toward -inf)
        done.push(self.a.cbz_fwd(false, false, AD));
        let toward_minf = self.a.bcond_fwd(Cond::Al);
        // toward zero: a step when the exact value is nearer zero (below a positive float,
        // above a negative one): down in magnitude
        let here = self.a.pos();
        self.a.fix_bcond(chop, here);
        self.a.eor_lsr(false, AD, AD, P, 31);
        done.push(self.a.cbz_fwd(false, false, AD));
        let mut minus = vec![self.a.bcond_fwd(Cond::Al)];
        // toward -inf: the bits down for a positive float, up for a negative one; toward
        // +inf the reverse
        let here = self.a.pos();
        self.a.fix_bcond(toward_minf, here);
        minus.push(self.a.tbz_fwd(false, P, 31));
        let mut plus = vec![self.a.bcond_fwd(Cond::Al)];
        let here = self.a.pos();
        self.a.fix_bcond(toward_pinf, here);
        plus.push(self.a.tbz_fwd(false, P, 31));
        minus.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        for p in plus {
            self.a.fix_any(p, here);
        }
        self.a.add_imm(false, P, P, 1);
        let stepped = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for p in minus {
            self.a.fix_any(p, here);
        }
        self.a.sub_imm(false, P, P, 1);
        let here = self.a.pos();
        self.a.fix_bcond(stepped, here);
        self.a.fmov_to_fp(false, FB, P);
        self.a.fcvt_ds(FE, FB);
        let here = self.a.pos();
        for p in done {
            self.a.fix_any(p, here);
        }
    }

    /// FCOMI/FCOMIP/FUCOMI/FUCOMIP ST(0), ST(`n`) (crate::x87::compare_eflags): ZF/PF/CF =
    /// 000 (>), 001 (<), 100 (=), 111 (unordered), OF/SF/AF cleared, materialized as COMIS
    /// does; C1 cleared (C0/C2/C3 unchanged). Unordered: IE (FCOMI any NaN, FUCOMI signalling ones only;
    /// masked, else the slow path; signalling NaNs always take it, they are quieted nowhere
    /// here but IE is the interpreter's). Scratch AD, X17, P. Returns the FCMP's position.
    fn comi(&mut self, n: u32, pop: bool, quiet: bool, s: &mut Slow) -> usize {
        self.phys(P, n);
        self.need(P, true, s);
        self.ld_sti(FB, P, n);
        self.need(TOP, true, s);
        self.ld_sti(FA, TOP, 0);
        let at = self.a.pos();
        self.a.fcmp_s(true, FA, FB);
        let un = self.a.bcond_fwd(Cond::Vs);
        self.cold_here(s, vec![un], ColdKind::ComiUn(quiet, ([0, n], 2)));
        // equal: a kept value decides (out of line; NZCV kept)
        let eq = self.a.bcond_fwd(Cond::Eq);
        self.cold_here(s, vec![eq], ColdKind::KeptEq(([0, n], 2)));
        self.a.cset(true, AD, Cond::Lt);
        self.a.cset(true, X17, Cond::Vs);
        self.a.cset(true, P, Cond::Eq);
        self.a.orr(true, P, P, X17);
        self.a.orr_lsl(true, AD, AD, X17, 2);
        self.a.orr_lsl(true, AD, AD, P, 6);
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.mov_imm(true, P, fl::ARITH);
        self.a.bic(true, X17, X17, P);
        self.a.orr(true, X17, X17, AD);
        self.a.str_uoff(8, X17, ST, off::RFLAGS);
        self.a.movz(true, FOP, MATERIALIZED as u32, 0);
        self.fop_stale = false;
        // (C1 cleared; C0, C2, C3 unchanged: SDM FCOMI, Rosetta agrees)
        self.c1(false);
        if pop {
            self.pop();
        }
        at
    }

    /// `Config::x87_neon_fcomi`: host NZCV as an FCMP leaves it (GT 0010, LT 1000, EQ 0110,
    /// unordered 0011) for the ZF/CF in the state's RFLAGS, after an FCOMI's helper: the nibble
    /// of 0x3682 at CF + 2 ZF. Scratch AD, X17.
    fn nzcv_of_comi(&mut self) {
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.ubfx(true, AD, X17, 6, 1);
        assert!(self.a.and_imm(true, X17, X17, 1));
        self.a.orr_lsl(true, X17, X17, AD, 1);
        self.a.lsl_imm(true, X17, X17, 2);
        self.a.mov_imm(true, AD, 0x3682);
        self.a.lsrv(true, AD, AD, X17);
        assert!(self.a.and_imm(true, AD, AD, 0xf));
        self.a.lsl_imm(true, AD, AD, 28);
        self.a.msr_nzcv(AD);
    }

    /// FSIN (`op` 0), FCOS (1), FSINCOS (2), FPTAN (3) of ST(0) (crate::x87's FSIN/FCOS/
    /// FSINCOS/FPTAN): C1 and C2 cleared, PE (unmasked: the slow path), ST(0) = sin / cos /
    /// sin / tan and FSINCOS pushes cos, FPTAN 1.0. In crate::x87::trig's range the kernel
    /// ([`Tr::trig_kernel`]); below it out of line; NaNs, infinities, |x| >= 2^40 and a full
    /// stack (FSINCOS, FPTAN) take the slow path. ST(0)'s kept value: the slow path (checked at
    /// the start). Scratch AD, X17, P, v16-v27.
    fn trig(&mut self, op: u8, s: &mut Slow) {
        use crate::x87::trig::{EXP_HI, EXP_LO};
        self.need(TOP, true, s);
        if op >= 2 {
            // the push's register must be empty before anything is written
            self.phys(P, 7);
            self.need(P, false, s);
        }
        self.ld_st(FA, TOP);
        self.a.fmov_from_fp(true, X17, FA);
        self.a.ubfx(true, X17, X17, 52, 11);
        self.a.sub_imm(false, X17, X17, EXP_LO as u32);
        self.a.cmp_imm(false, X17, (EXP_HI - EXP_LO) as u32);
        let edge = self.a.bcond_fwd(Cond::Hs);
        let ec = s.cold.len();
        s.cold.push(Cold {
            at: vec![edge],
            back: 0,
            what: ColdKind::TrigEdge(op),
        });
        // inexact (a transcendental of a nonzero double): PE, unmasked the slow path
        s.b14.push(self.a.tbz_fwd(false, CS, 5));
        self.trig_kernel(op);
        self.a.orr_imm(false, CS, CS, SW_PE);
        s.cold[ec].back = self.a.pos();
        // C1 and C2 cleared (crate::x87::trig_check)
        self.a
            .and_imm(false, CS, CS, !(0x600u64 << 16) & 0xffff_ffff);
        self.st_st(FR, TOP);
        if op >= 2 {
            self.push_unchecked(FE, s);
        }
    }

    /// FR (and FE for FSINCOS: cos; FPTAN: 1.0) = crate::x87::trig's results for FA, the same
    /// operations in the same order as `trig::kernel` and `trig::sin/cos/tan`, on the constants
    /// of `trig::K` (through the host slot). Scratch AD (k), X17, v16-v27 (the YMM pool's
    /// copies are forgotten after an x87 instruction).
    fn trig_kernel(&mut self, op: u8) {
        use crate::x87::trig::{COS0, SIN0};
        const C0: V = 24;
        const C1: V = 25;
        const ACC: V = 26;
        const W: V = 27;
        const HALF: V = 16;
        const ONE: V = 17;
        let k = |i: usize| (8 * i) as i32;
        self.host_addr(X17, super::super::HostSlot::X87Trig);
        // kf = x * 2/pi rounded (nearest-even), its quadrant in AD
        self.a.ldp_d(C0, C1, X17, k(0));
        self.a.fmul_s(true, FB, FA, C0);
        self.a.frintn_d(FB, FB);
        self.a.fcvt_i64(true, true, AD, FB);
        // r = x - kf * pi66/2 exactly: t = x - kf * P1 (exact), p = kf * P2 (exact), hi =
        // t - p (FU), lo = (t - (hi - bb)) - (p + bb) with bb = hi - t (TwoSum)
        self.a.fma_s(1, true, FR, FB, C1, FA);
        self.a.ldp_d(C0, C1, X17, k(2));
        self.a.fmul_s(true, FE, FB, C0);
        self.a.fsub_s(true, FU, FR, FE);
        self.a.fsub_s(true, C0, FU, FR);
        self.a.fsub_s(true, FT, FU, C0);
        self.a.fsub_s(true, FT, FR, FT);
        self.a.fadd_s(true, C1, FE, C0);
        self.a.fsub_s(true, FE, FT, C1);
        self.a.fmov_d(FR, FU);
        // FR = hi, FE = lo; z = hi^2 (FT), hz = z / 2 (FB)
        self.a.fmul_s(true, FT, FR, FR);
        self.a.ldp_d(HALF, ONE, X17, k(20));
        self.a.fmul_s(true, FB, HALF, FT);
        // sin's polynomial (Horner, one FMA a coefficient) into ACC
        let horner = |t: &mut Self, first: usize| {
            t.a.ldp_d(C0, C1, X17, k(first));
            t.a.fma_s(0, true, ACC, C0, FT, C1);
            for i in (first + 2..first + 8).step_by(2) {
                t.a.ldp_d(C0, C1, X17, k(i));
                t.a.fma_s(0, true, ACC, ACC, FT, C0);
                t.a.fma_s(0, true, ACC, ACC, FT, C1);
            }
        };
        horner(self, SIN0);
        // s = hi + v, v = (hi * z) * ps + (lo - lo * hz); FU = s, FA = sl (FPTAN)
        self.a.fmul_s(true, FA, FR, FT);
        self.a.fmul_s(true, FA, FA, ACC);
        self.a.fma_s(1, true, FU, FE, FB, FE);
        self.a.fadd_s(true, FA, FA, FU);
        self.a.fadd_s(true, FU, FR, FA);
        if op == 3 {
            self.a.fsub_s(true, C0, FU, FR);
            self.a.fsub_s(true, FA, FA, C0);
        }
        // cos's polynomial
        horner(self, COS0);
        // zl = hi * hi - z (C0), w = 1 - hz (W), werr = (1 - w) - hz (C1)
        self.a.fma_s(3, true, C0, FR, FR, FT);
        self.a.fsub_s(true, W, ONE, FB);
        self.a.fsub_s(true, C1, ONE, W);
        self.a.fsub_s(true, C1, C1, FB);
        // u = (werr - zl / 2) - hi * lo; tc = z^2 * pc + u; c = w + tc
        self.a.fma_s(1, true, C1, HALF, C0, C1);
        self.a.fma_s(1, true, C1, FR, FE, C1);
        self.a.fmul_s(true, C0, FT, FT);
        self.a.fma_s(0, true, C1, C0, ACC, C1);
        self.a.fadd_s(true, FT, W, C1);
        if op == 3 {
            // cl = tc - (c - w) (FB)
            self.a.fsub_s(true, C0, FT, W);
            self.a.fsub_s(true, FB, C1, C0);
        }
        // s (FU, sl FA), c (FT, cl FB); quadrant q = AD & 3
        self.a.tst_imm(true, AD, 1);
        match op {
            3 => {
                // q odd: -(c / s), else s / c, each a double-double quotient corrected once
                self.a.fcsel_d(C0, FT, FU, Cond::Ne);
                self.a.fcsel_d(C1, FB, FA, Cond::Ne);
                self.a.fcsel_d(W, FU, FT, Cond::Ne);
                self.a.fcsel_d(ACC, FA, FB, Cond::Ne);
                self.a.fdiv_s(true, FR, C0, W);
                self.a.fma_s(1, true, C0, FR, W, C0);
                self.a.fadd_s(true, C0, C0, C1);
                self.a.fma_s(1, true, C0, FR, ACC, C0);
                self.a.fdiv_s(true, C0, C0, W);
                self.a.fadd_s(true, FR, FR, C0);
                self.a.fneg_d(C0, FR);
                self.a.fcsel_d(FR, C0, FR, Cond::Ne);
                self.a.fmov_d(FE, ONE);
            }
            _ => {
                // sin = (q odd ? c : s), negated when q & 2; cos = (q odd ? s : c), negated
                // when (q ^ q >> 1) & 1
                self.a.fcsel_d(C0, FT, FU, Cond::Ne);
                self.a.fcsel_d(C1, FU, FT, Cond::Ne);
                if op != 1 {
                    self.a.fneg_d(FR, C0);
                    self.a.tst_imm(true, AD, 2);
                    self.a.fcsel_d(FR, FR, C0, Cond::Ne);
                }
                if op != 0 {
                    let d = if op == 1 { FR } else { FE };
                    self.a.fneg_d(d, C1);
                    self.a.eor_lsr(true, X17, AD, AD, 1);
                    self.a.tst_imm(true, X17, 1);
                    self.a.fcsel_d(d, d, C1, Cond::Ne);
                }
            }
        }
    }

    /// `vd` = `vn` rounded to an integer by the control word's RC (crate::x87::round_rc).
    fn round_rc(&mut self, vd: V, vn: V) {
        // every rounding, then RC's pick by its two bits (no branch: EU3 runs under a directed
        // RC, most code under round-to-nearest). Scratch FT, FU, FR (vd, vn not among them).
        self.a.frintn_d(vd, vn);
        self.a.frintm_d(FT, vn);
        self.a.frintp_d(FU, vn);
        self.a.frintz_d(FR, vn);
        self.a.tst_imm(false, CS, 0x400);
        self.a.fcsel_d(FT, FT, vd, Cond::Ne);
        self.a.fcsel_d(FU, FR, FU, Cond::Ne);
        self.a.tst_imm(false, CS, 0x800);
        self.a.fcsel_d(vd, FU, FT, Cond::Ne);
    }

    /// Under 24-bit precision control (control word bits 8-9 zero): FR (a double result whose
    /// error against the exact result has the sign of FE, or FE zero when exact) rounded to a
    /// 24-bit significand, nearest-even, and FE replaced by a value whose sign is that of the
    /// new error (crate::x87::round24; the callers read only FE's sign and whether it is
    /// zero). Zeros, infinities and NaNs are kept; a double subnormal result takes the slow
    /// path. A carry into the exponent may give an infinity, which the callers' overflow
    /// check (a screened run's first pass: the check here) sends to the slow path. Scratch: AD,
    /// X17.
    fn round24(&mut self, s: &mut Slow) {
        let mut done19 = Vec::new();
        self.a.tst_imm(false, CS, 0x300);
        done19.push(self.a.bcond_fwd(Cond::Ne));
        let scr = self.x87_scr.is_some();
        self.a.fmov_from_fp(true, AD, FR);
        // the 29 bits below the 24-bit significand zero: exact already (FE kept); this also
        // keeps zeros and infinities (NaN cannot occur)
        self.a.tst_imm(true, AD, 0x1fff_ffff);
        done19.push(self.a.bcond_fwd(Cond::Eq));
        // a subnormal (nonzero) result: the slow path
        self.a.tst_imm(true, AD, 0x7ff0_0000_0000_0000);
        s.b19.push(self.a.bcond_fwd(Cond::Eq));
        // below half: down; above: up; exactly half: the error's sign decides, or (exact)
        // the kept bit's parity
        let down0 = self.a.tbz_fwd(false, AD, 28);
        self.a.tst_imm(true, AD, 0x0fff_ffff);
        let up0 = self.a.bcond_fwd(Cond::Ne);
        self.a.fcmp_zero(true, FE);
        let tie_exact = self.a.bcond_fwd(Cond::Eq);
        self.a.fmov_from_fp(true, X17, FE);
        self.a.eor(true, X17, X17, AD);
        let up1 = self.a.tbz_fwd(false, X17, 63);
        let down1 = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(tie_exact, here);
        let down2 = self.a.tbz_fwd(false, AD, 29);
        // up: the truncated significand plus one unit; the new error is opposite to the result
        let here = self.a.pos();
        self.a.fix_bcond(up0, here);
        self.a.fix_tbz(up1, here);
        self.a.orr_imm(true, AD, AD, 0x1fff_ffff);
        self.a.add_imm(true, AD, AD, 1);
        if scr {
            // (a first pass has no overflow check after this: a carry to infinity, slow)
            self.a.ubfx(true, X17, AD, 52, 11);
            self.a.cmp_imm(false, X17, 0x7ff);
            s.b19.push(self.a.bcond_fwd(Cond::Eq));
        }
        self.a.eor_imm(true, X17, AD, 1 << 63);
        let set = self.a.bcond_fwd(Cond::Al);
        // down: truncated; the new error has the result's sign
        let here = self.a.pos();
        self.a.fix_tbz(down0, here);
        self.a.fix_bcond(down1, here);
        self.a.fix_tbz(down2, here);
        self.a.and_imm(true, AD, AD, !0x1fff_ffffu64);
        self.a.mov(true, X17, AD);
        let here = self.a.pos();
        self.a.fix_bcond(set, here);
        self.a.fmov_to_fp(true, FR, AD);
        self.a.fmov_to_fp(true, FE, X17);
        let here = self.a.pos();
        for p in done19 {
            self.a.fix_bcond(p, here);
        }
    }

    /// `Config::x87_window`: NZCV of comparing the exponent field of `v` minus 123 (2^-900,
    /// [`SMALL_BITS`]) with 0x7fe - 123, unsigned: HS when |v| < 2^-900 or |v| >= 2^1023
    /// (zeros, subnormals, infinities and NaNs among them). Scratch `r`.
    fn window(&mut self, r: R, v: V) {
        self.a.fmov_from_fp(true, r, v);
        self.a.ubfx(true, r, r, 52, 11);
        self.a.sub_imm(false, r, r, 1023 - 900);
        self.a.cmp_imm(false, r, 0x7fe - (1023 - 900));
    }

    fn epilogue(&mut self) {
        self.a.str_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        self.a.str_uoff(4, CS, ST, off::X87_CW_SW);
    }

    /// rd = physical register of ST(i).
    fn phys(&mut self, rd: R, i: u32) {
        self.a.add_imm(false, rd, TOP, i & 7);
        self.a.and_imm(false, rd, rd, 7);
    }

    /// Slow path unless physical register `p` is valid (or empty).
    fn need(&mut self, p: R, valid: bool, s: &mut Slow) {
        self.a.lsrv(false, X17, TAGS, p);
        s.b14.push(self.a.tbz_fwd(!valid, X17, 0));
    }

    /// Physical register `dst` (its exact-value bits clear: the caller's write cleared them)
    /// takes the exact value kept for `src`, if any: the bits, the 64-bit part and the
    /// sign/exponent word. Usually no register has one: a load and a CBZ. Scratch AD, X17.
    fn copy_exact(&mut self, dst: R, src: R, s: &mut Slow) {
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let kept = self.a.cbz_fwd(false, true, X17);
        self.cold_here(s, vec![kept], ColdKind::CopyExact(dst, src));
    }

    /// [`Tr::copy_exact`]'s out-of-line part (the mask in X17).
    fn copy_exact_cold(&mut self, dst: R, src: R) {
        self.a.lsrv(false, X17, X17, src);
        self.a.ubfx(false, AD, X17, 8, 1);
        self.a.and_imm(false, X17, X17, 1);
        self.a.orr_lsl(false, X17, X17, AD, 8);
        let none2 = self.a.cbz_fwd(false, false, X17);
        self.a.lslv(false, X17, X17, dst);
        self.a.ldr_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        self.a.orr(false, AD, AD, X17);
        self.a.str_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        self.a.add_imm(true, AD, ST, off::X87 + x87off::EXACT_M);
        self.a.ldr_reg(8, X17, AD, src, true);
        self.a.str_reg(8, X17, AD, dst, true);
        self.a.add_imm(true, AD, ST, off::X87 + x87off::EXACT_SE);
        self.a.ldr_reg(2, X17, AD, src, true);
        self.a.str_reg(2, X17, AD, dst, true);
        let here = self.a.pos();
        self.a.fix_bcond(none2, here);
    }

    /// Swap the exact values kept for physical registers `p` and `q` (bits, 64-bit parts and
    /// sign/exponent words; FXCH). Nothing but a load and a CBZ when none is kept. Scratch AD,
    /// X17, FT.
    fn swap_exact(&mut self, p: R, q: R, s: &mut Slow) {
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let kept = self.a.cbz_fwd(false, true, X17);
        self.cold_here(s, vec![kept], ColdKind::SwapExact(p, q));
    }

    /// [`Tr::swap_exact`]'s out-of-line part (the mask in X17).
    fn swap_exact_cold(&mut self, p: R, q: R) {
        // the bits: x = ((m >> p) ^ (m >> q)) & 0x101; m ^= x << p | x << q
        self.a.lsrv(false, AD, X17, p);
        self.a.lsrv(false, X17, X17, q);
        self.a.eor(false, X17, X17, AD);
        self.a.ubfx(false, AD, X17, 8, 1);
        self.a.and_imm(false, X17, X17, 1);
        self.a.orr_lsl(false, X17, X17, AD, 8);
        self.a.lslv(false, AD, X17, p);
        self.a.lslv(false, X17, X17, q);
        self.a.orr(false, X17, X17, AD);
        self.a.ldr_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        self.a.eor(false, AD, AD, X17);
        self.a.str_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        // the values (stale ones of registers without a kept value move too: harmless)
        self.a.add_imm(true, AD, ST, off::X87 + x87off::EXACT_M);
        self.a.ldr_reg(8, X17, AD, p, true);
        self.a.fmov_to_fp(true, FT, X17);
        self.a.ldr_reg(8, X17, AD, q, true);
        self.a.str_reg(8, X17, AD, p, true);
        self.a.fmov_from_fp(true, X17, FT);
        self.a.str_reg(8, X17, AD, q, true);
        self.a.add_imm(true, AD, ST, off::X87 + x87off::EXACT_SE);
        self.a.ldr_reg(2, X17, AD, p, true);
        self.a.fmov_to_fp(false, FT, X17);
        self.a.ldr_reg(2, X17, AD, q, true);
        self.a.str_reg(2, X17, AD, p, true);
        self.a.fmov_from_fp(false, X17, FT);
        self.a.str_reg(2, X17, AD, q, true);
    }

    /// Slow path when physical register `p` has an exact value kept (the double is not its
    /// value: crate::x87 computes with the kept one). Usually no register has one: a load
    /// and a CBZ. Scratch X17.
    fn no_exact(&mut self, sts: &[u32], s: &mut Slow) {
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let kept = self.a.cbz_fwd(false, true, X17);
        let mut v = [0u32; 2];
        v[..sts.len()].copy_from_slice(sts);
        self.cold_here(s, vec![kept], ColdKind::NoExact(v, sts.len() as u8));
    }

    /// FST/FSTP m32 (`m32`) / m64 of ST(0) with a kept value (crate::x87::store_narrow): the
    /// value (an 80-bit one, or a FILD m64 integer) rounded to the format by RC; PE when
    /// inexact (unmasked: the slow path), C1 when rounded up in magnitude; P = the format's
    /// bits, then a branch to `store`. No kept value for ST(0): a branch to `back`. A result
    /// outside the format's normal range (UE, OE), an empty ST(0) and an unnormal value take
    /// the slow path. X17 = exact_mask on entry; scratch AD, X17, P, LR.
    fn st_kept(&mut self, m32: bool, back: usize, store: usize, s: &mut Slow) {
        let (p, bias, emax, top) = if m32 {
            (24u32, 127u32, 254u32, 31u32)
        } else {
            (53, 1023, 2046, 63)
        };
        self.a.lsrv(false, X17, X17, TOP);
        let int = self.a.tbz_fwd(true, X17, 8);
        let none = self.a.tbz_fwd(false, X17, 0);
        self.a.fix_tbz(none, back);
        // an empty ST(0) (stale kept bits): the slow path
        self.a.lsrv(false, AD, TAGS, TOP);
        s.b14.push(self.a.tbz_fwd(false, AD, 0));
        // the 80-bit value: S (P, bit 63 set), H = sign << top | (exponent + bias - 1) << (p - 1)
        // (LR), the biased exponent in 1..=emax
        self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
        self.a.ldr_reg(8, P, X17, TOP, true);
        self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_SE);
        self.a.ldr_reg(2, AD, X17, TOP, true);
        s.b14.push(self.a.tbz_fwd(false, P, 63));
        self.a.and_imm(false, X17, AD, 0x7fff);
        let mut d = 16383 - bias + 1;
        while d > 0 {
            let k = d.min(4095);
            self.a.sub_imm(false, X17, X17, k);
            d -= k;
        }
        self.a.cmp_imm(false, X17, emax - 1);
        s.b19.push(self.a.bcond_fwd(Cond::Hi));
        self.a.lsl_imm(true, LR, X17, p - 1);
        self.a.lsr_imm(false, X17, AD, 15);
        self.a.orr_lsl(true, LR, LR, X17, top);
        let round = self.a.bcond_fwd(Cond::Al);
        // a FILD m64 integer (nonzero): |v| normalized, exponent 63 - clz
        let here = self.a.pos();
        self.a.fix_tbz(int, here);
        // (the TAGS check as above)
        self.a.lsrv(false, AD, TAGS, TOP);
        s.b14.push(self.a.tbz_fwd(false, AD, 0));
        self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
        self.a.ldr_reg(8, P, X17, TOP, true);
        self.a.lsr_imm(true, LR, P, 63);
        self.a.sub(true, X17, ZR, P);
        self.a.cmp_imm(true, P, 0);
        self.a.csel(true, P, X17, P, Cond::Lt);
        self.a.clz(true, AD, P);
        self.a.lslv(true, P, P, AD);
        self.a.mov_imm(false, X17, (62 + bias) as u64);
        self.a.sub(false, X17, X17, AD);
        self.a.lsl_imm(true, X17, X17, p - 1);
        self.a.orr_lsl(true, LR, X17, LR, top);
        let here = self.a.pos();
        self.a.fix_bcond(round, here);
        // P = S rounded to p bits (the integer bit included; 2^p on a carry), X17 = rounded up,
        // AD = inexact; H + K is the format's bits (a carry increments the exponent)
        self.round_sig(64 - p, top, s);
        self.a.add(true, P, P, LR);
        // overflow (OE): the slow path
        self.a.ubfx(true, LR, P, p - 1, 64 - p - (63 - top));
        self.a.cmp_imm(false, LR, emax + 1);
        s.b19.push(self.a.bcond_fwd(Cond::Eq));
        let exact = self.a.cbz_fwd(false, false, AD);
        s.b14.push(self.a.tbz_fwd(false, CS, 5));
        self.a.orr_imm(false, CS, CS, SW_PE);
        let here = self.a.pos();
        self.a.fix_bcond(exact, here);
        self.a.bfi(false, CS, X17, 16 + 9, 1);
        let at = self.a.pos();
        self.a.b(at, store);
    }

    /// P (bit 63 set) rounded to 64 - `drop` bits by RC: P = the kept bits (P >> drop, plus
    /// one when rounded up), X17 = rounded up in magnitude, AD = inexact. The sign is bit
    /// `sign` of LR. Scratch none else.
    fn round_sig(&mut self, drop: u32, sign: u32, _s: &mut Slow) {
        self.a.tst_imm(true, P, (1u64 << drop) - 1);
        self.a.cset(false, AD, Cond::Ne);
        self.a.ubfx(false, X17, CS, 10, 2);
        let dir = self.a.cbz_fwd(false, true, X17);
        // nearest: the guard bit, then the rest or (a tie) the last kept bit
        self.a.ubfx(true, X17, P, drop - 1, 1);
        let mut done = vec![self.a.cbz_fwd(false, false, X17)];
        self.a.tst_imm(true, P, (1u64 << (drop - 1)) - 1);
        done.push(self.a.bcond_fwd(Cond::Ne));
        self.a.ubfx(true, X17, P, drop, 1);
        done.push(self.a.bcond_fwd(Cond::Al));
        // directed: up in magnitude when inexact and RC + sign = 2 (down and negative, up and
        // positive)
        let here = self.a.pos();
        self.a.fix_bcond(dir, here);
        self.a.add_lsr(true, X17, X17, LR, sign);
        self.a.cmp_imm(false, X17, 2);
        self.a.cset(false, X17, Cond::Eq);
        self.a.and(false, X17, X17, AD);
        let here = self.a.pos();
        for p in done {
            self.a.fix_any(p, here);
        }
        self.a.lsr_imm(true, P, P, drop);
        self.a.add(true, P, P, X17);
    }

    /// A compare whose doubles (FA = ST(`regs[0]`), FB = ST(`regs[1]`), or FB the memory
    /// operand when `n` is 1) are equal, with exact_mask nonzero: the 80-bit values compared
    /// (crate::x87's f80::cmp), NZCV set as FCMP would for them as far as a consumer reads it
    /// (N: less, Z: equal, V clear: `NZ_FCMP`'s lt (N≠V), le and vs read as after FCMP; C as
    /// CMP leaves it, which no consumer reads). Equal doubles of a kept value are
    /// finite, nonzero and of one sign unless one is zero, denormal or infinite (the slow
    /// path, as a kept FILD m64 integer and an unnormal). No kept value: NZCV untouched.
    /// Scratch AD, X17, LR.
    fn kept_eq(&mut self, regs: [u32; 2], n: u8, s: &mut Slow) {
        // (no flag-setting instruction until a kept operand is found: the NZCV of the double
        // compare stays for the fast path; equal zeros next to some other register's kept
        // value are common)
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let mut kept = Vec::new();
        for &i in &regs[..n.min(2) as usize] {
            self.phys(AD, i);
            self.a.lsrv(false, AD, X17, AD);
            kept.push(self.a.tbz_fwd(true, AD, 0));
            kept.push(self.a.tbz_fwd(true, AD, 8));
        }
        let none = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for p in kept {
            self.a.fix_tbz(p, here);
        }
        let b = (n == 2).then_some(regs[1]);
        self.op80(Some(regs[0]), FA, false, AD, s);
        self.op80(b, FB, false, X17, s);
        self.a.cmp(false, AD, X17);
        let decided = self.a.bcond_fwd(Cond::Ne);
        self.op80(Some(regs[0]), FA, true, AD, s);
        self.op80(b, FB, true, X17, s);
        self.a.cmp(true, AD, X17);
        let here = self.a.pos();
        self.a.fix_bcond(decided, here);
        // r = +1 / -1 / 0 by magnitude, negated for negative operands; then CMP r, 0
        self.a.cset(false, AD, Cond::Hi);
        self.a.cset(false, X17, Cond::Lo);
        self.a.sub(true, AD, AD, X17);
        self.a.fmov_from_fp(true, X17, FA);
        let pos = self.a.tbz_fwd(false, X17, 63);
        self.a.sub(true, AD, ZR, AD);
        let here = self.a.pos();
        self.a.fix_tbz(pos, here);
        self.a.cmp_imm(true, AD, 0);
        let here = self.a.pos();
        self.a.fix_bcond(none, here);
    }

    /// `rd` = the biased 15-bit exponent (`sig` false) or the 64-bit significand of ST(`st`)'s
    /// exact value (its kept 80-bit value, else its double `v`), or of the double `v` (`st`
    /// None). A kept FILD m64 integer, an unnormal, and a double that is zero, denormal,
    /// infinite or a NaN: the slow path. Scratch LR (and `rd`).
    fn op80(&mut self, st: Option<u32>, v: V, sig: bool, rd: R, s: &mut Slow) {
        let mut done = None;
        if let Some(i) = st {
            self.phys(LR, i);
            self.a.ldr_uoff(4, rd, ST, off::X87 + x87off::EXACT_MASK);
            self.a.lsrv(false, rd, rd, LR);
            s.b14.push(self.a.tbz_fwd(true, rd, 8));
            let plain = self.a.tbz_fwd(false, rd, 0);
            if sig {
                self.a.add_imm(true, rd, ST, off::X87 + x87off::EXACT_M);
                self.a.ldr_reg(8, rd, rd, LR, true);
                s.b14.push(self.a.tbz_fwd(false, rd, 63));
            } else {
                self.a.add_imm(true, rd, ST, off::X87 + x87off::EXACT_SE);
                self.a.ldr_reg(2, rd, rd, LR, true);
                self.a.and_imm(false, rd, rd, 0x7fff);
            }
            done = Some(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_tbz(plain, here);
        }
        self.a.fmov_from_fp(true, rd, v);
        if sig {
            self.a.lsl_imm(true, rd, rd, 12);
            self.a.lsr_imm(true, rd, rd, 1);
            self.a.orr_imm(true, rd, rd, 1 << 63);
        } else {
            self.a.ubfx(true, rd, rd, 52, 11);
            self.a.sub_imm(false, rd, rd, 1);
            self.a.cmp_imm(false, rd, 2045);
            s.b19.push(self.a.bcond_fwd(Cond::Hi));
            for k in [4095, 4095, 4095, 3076] {
                self.a.add_imm(false, rd, rd, k);
            }
        }
        if let Some(p) = done {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
        }
    }

    /// `Config::x87_kept`: FADD/FSUB/FSUBR/FMUL (`kind` as [`Tr::arith`]) of ST(`dst`) (FA) and
    /// ST(`src`) (FB; None: the memory operand, in FB) when one of them has a kept 80-bit value
    /// (X17 = exact_mask; neither: a branch to `back`), as crate::x87 computes it under 64-bit
    /// precision: the operands' 64-bit significands (op80) multiplied into 128 bits (UMULH,
    /// MUL), or the smaller aligned to the larger in 128 bits with a sticky bit below and added
    /// or subtracted, normalized, rounded to 64 bits by RC; PE when inexact (unmasked: the slow
    /// path), C1 when rounded up in magnitude; FR = the result's double and the 80-bit value
    /// kept for ST(`dst`) unless the double holds it; then a branch to `end` (P = ST(`dst`)'s
    /// physical register). The slow path: another precision control, a zero, denormal,
    /// infinite or NaN operand (kept or not), a kept integer or unnormal, a zero or cancelled
    /// sum (the top 64 bits), a result outside the 80-bit normal range or the double's
    /// (ext80_double). Scratch AD, X17, LR, TOP and TAGS (reloaded), FT, FE.
    fn kept_arith(
        &mut self,
        kind: u8,
        dst: u32,
        src: Option<u32>,
        back: usize,
        end: usize,
        s: &mut Slow,
    ) {
        self.phys(AD, dst);
        self.a.lsrv(false, AD, X17, AD);
        if let Some(n) = src {
            self.phys(LR, n);
            self.a.lsrv(false, LR, X17, LR);
            self.a.orr(false, AD, AD, LR);
        }
        self.a.lsr_imm(false, LR, AD, 8);
        self.a.orr(false, AD, AD, LR);
        assert!(self.a.tst_imm(false, AD, 1));
        let none = self.a.bcond_fwd(Cond::Eq);
        self.a.fix_bcond(none, back);
        // 64-bit precision only
        self.a.ubfx(false, AD, CS, 8, 2);
        self.a.cmp_imm(false, AD, 3);
        s.b19.push(self.a.bcond_fwd(Cond::Ne));
        // A op B: FA op FB, FSUBR FB - FA
        let (a, va, b, vb) = if kind == 5 {
            (src, FB, Some(dst), FA)
        } else {
            (Some(dst), FA, src, FB)
        };
        // significands AD (A), P (B); biased exponents TAGS (A), X17 (B), each in 1..=0x7ffe
        // (op80 needs TOP until the last)
        self.op80(a, va, true, AD, s);
        self.op80(b, vb, true, P, s);
        self.op80(a, va, false, TAGS, s);
        self.op80(b, vb, false, X17, s);
        self.a.mov_imm(false, LR, 0x7ffd);
        for e in [TAGS, X17] {
            self.a.sub_imm(false, TOP, e, 1);
            self.a.cmp(false, TOP, LR);
            s.b19.push(self.a.bcond_fwd(Cond::Hi));
        }
        // LR: bit 0 A's sign, bit 1 B's (negated for FSUB/FSUBR)
        self.a.fmov_from_fp(true, LR, va);
        self.a.lsr_imm(true, LR, LR, 63);
        self.a.fmov_from_fp(true, TOP, vb);
        self.a.lsr_imm(true, TOP, TOP, 63);
        if kind != 0 && kind != 1 {
            assert!(self.a.eor_imm(false, TOP, TOP, 1));
        }
        self.a.orr_lsl(false, LR, LR, TOP, 1);
        // then: S (AD), the bits below it F (X17), the biased exponent TOP (32-bit, wrapping
        // when tiny), LR bit 1 the sign, bit 2 a sticky bit below F
        if kind == 1 {
            self.a.add(false, TOP, TAGS, X17);
            for k in [4095, 4095, 4095, 4095, 2] {
                self.a.sub_imm(false, TOP, TOP, k);
            }
            self.a.eor_lsr(false, LR, LR, LR, 1);
            assert!(self.a.and_imm(false, LR, LR, 1));
            self.a.lsl_imm(false, LR, LR, 1);
            self.a.umulh(X17, AD, P);
            self.a.mul(true, P, AD, P);
            let norm = self.a.tbz_fwd(true, X17, 63);
            self.a.extr(true, X17, X17, P, 63);
            self.a.lsl_imm(true, P, P, 1);
            self.a.sub_imm(false, TOP, TOP, 1);
            let here = self.a.pos();
            self.a.fix_tbz(norm, here);
            self.a.mov(true, AD, X17);
            self.a.mov(true, X17, P);
        } else {
            // |A| against |B|
            self.a.cmp(false, TAGS, X17);
            let decided = self.a.bcond_fwd(Cond::Ne);
            self.a.cmp(true, AD, P);
            let here = self.a.pos();
            self.a.fix_bcond(decided, here);
            // LR: bit 0 an effective subtraction, bit 1 the larger's sign (flags kept)
            self.a.lsr_imm(false, TOP, LR, 1);
            self.a.csel(false, TOP, TOP, LR, Cond::Lo);
            assert!(self.a.and_imm(false, TOP, TOP, 1));
            self.a.eor_lsr(false, LR, LR, LR, 1);
            assert!(self.a.and_imm(false, LR, LR, 1));
            self.a.orr_lsl(false, LR, LR, TOP, 1);
            // equal magnitudes subtracted: a zero, the slow path
            let ne = self.a.bcond_fwd(Cond::Ne);
            s.b14.push(self.a.tbz_fwd(true, LR, 0));
            let here = self.a.pos();
            self.a.fix_bcond(ne, here);
            // the larger first: TOP its exponent, TAGS the distance, AD and P the significands
            self.a.csel(false, TOP, X17, TAGS, Cond::Lo);
            self.a.sub(false, TAGS, TAGS, X17);
            self.a.sub(false, X17, ZR, TAGS);
            self.a.csel(false, TAGS, X17, TAGS, Cond::Lo);
            self.a.csel(true, X17, P, AD, Cond::Lo);
            self.a.csel(true, P, AD, P, Cond::Lo);
            self.a.mov(true, AD, X17);
            // the smaller aligned: P:X17 = its significand << (64 - d), the bits shifted out of
            // the 128 a sticky bit (LR bit 2)
            self.a.cmp_imm(false, TAGS, 64);
            let far = self.a.bcond_fwd(Cond::Hi);
            self.a.sub(false, X17, ZR, TAGS);
            self.a.lslv(true, X17, P, X17);
            self.a.lsrv(true, P, P, TAGS);
            self.a.cmp_imm(false, TAGS, 0);
            self.a.csel(true, X17, ZR, X17, Cond::Eq);
            self.a.cmp_imm(false, TAGS, 64);
            self.a.csel(true, P, ZR, P, Cond::Eq);
            let mut aligned = vec![self.a.bcond_fwd(Cond::Al)];
            let here = self.a.pos();
            self.a.fix_bcond(far, here);
            self.a.cmp_imm(false, TAGS, 128);
            let huge = self.a.bcond_fwd(Cond::Hs);
            self.a.sub(false, X17, ZR, TAGS);
            self.a.lslv(true, X17, P, X17);
            self.a.cmp_imm(true, X17, 0);
            self.a.cset(false, X17, Cond::Ne);
            self.a.orr_lsl(false, LR, LR, X17, 2);
            self.a.lsrv(true, X17, P, TAGS);
            self.a.mov(true, P, ZR);
            aligned.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(huge, here);
            self.a.mov(true, X17, ZR);
            self.a.mov(true, P, ZR);
            assert!(self.a.orr_imm(false, LR, LR, 4));
            let here = self.a.pos();
            for p in aligned {
                self.a.fix_bcond(p, here);
            }
            let sub = self.a.tbz_fwd(true, LR, 0);
            // AD:0 + P:X17, a carry out shifted back in (its last bit sticky)
            self.a.adds(true, AD, AD, P);
            let nc = self.a.bcond_fwd(Cond::Lo);
            assert!(self.a.and_imm(false, P, X17, 1));
            self.a.orr_lsl(false, LR, LR, P, 2);
            self.a.extr(true, X17, AD, X17, 1);
            self.a.lsr_imm(true, AD, AD, 1);
            assert!(self.a.orr_imm(true, AD, AD, 1 << 63));
            self.a.add_imm(false, TOP, TOP, 1);
            let here = self.a.pos();
            self.a.fix_bcond(nc, here);
            let added = self.a.bcond_fwd(Cond::Al);
            // AD:0 - P:X17, one more below with the sticky bit (the exact value lies between)
            let here = self.a.pos();
            self.a.fix_tbz(sub, here);
            self.a.subs(true, X17, ZR, X17);
            self.a.sbc(true, AD, AD, P);
            let nst = self.a.tbz_fwd(false, LR, 2);
            self.a.subs_imm(true, X17, X17, 1);
            self.a.sbc(true, AD, AD, ZR);
            let here = self.a.pos();
            self.a.fix_tbz(nst, here);
            // normalized (a sticky bit only when B < 2^-63 A: one bit at most); the top 64 bits
            // cancelled: the slow path
            s.b19.push(self.a.cbz_fwd(true, false, AD));
            self.a.clz(true, TAGS, AD);
            let normed = self.a.cbz_fwd(false, false, TAGS);
            self.a.lslv(true, AD, AD, TAGS);
            self.a.sub(false, P, ZR, TAGS);
            self.a.lsrv(true, P, X17, P);
            self.a.orr(true, AD, AD, P);
            self.a.lslv(true, X17, X17, TAGS);
            self.a.sub(false, TOP, TOP, TAGS);
            let here = self.a.pos();
            self.a.fix_bcond(normed, here);
            self.a.fix_bcond(added, here);
        }
        // F with the sticky bit in its last (far below the half: the exact value's side of
        // it); LR = the sign (bit 1), inexact (bit 0); TAGS = rounded up in magnitude
        self.a.ubfx(false, P, LR, 2, 1);
        self.a.orr(true, X17, X17, P);
        assert!(self.a.and_imm(false, LR, LR, 2));
        self.a.mov(true, TAGS, ZR);
        let exact = self.a.cbz_fwd(true, false, X17);
        assert!(self.a.orr_imm(false, LR, LR, 1));
        // nearest: F above one half, or one half and S odd; down: negative; up: positive
        self.a.ubfx(false, P, CS, 10, 2);
        self.a.mov_imm(true, TAGS, 1 << 63);
        self.a.cmp(true, X17, TAGS);
        self.a.cset(false, TAGS, Cond::Hi);
        assert!(self.a.and_imm(false, X17, AD, 1));
        self.a.csel(false, TAGS, X17, TAGS, Cond::Eq);
        self.a.ubfx(false, X17, LR, 1, 1);
        self.a.cmp_imm(false, P, 1);
        self.a.csel(false, TAGS, X17, TAGS, Cond::Eq);
        assert!(self.a.eor_imm(false, X17, X17, 1));
        self.a.cmp_imm(false, P, 2);
        self.a.csel(false, TAGS, X17, TAGS, Cond::Eq);
        self.a.cmp_imm(false, P, 3);
        self.a.csel(false, TAGS, ZR, TAGS, Cond::Eq);
        // all ones rounded up: 2^63, the exponent one higher
        self.a.adds(true, AD, AD, TAGS);
        let nc = self.a.bcond_fwd(Cond::Lo);
        self.a.mov_imm(true, AD, 1 << 63);
        self.a.add_imm(false, TOP, TOP, 1);
        let here = self.a.pos();
        self.a.fix_bcond(nc, here);
        self.a.fix_bcond(exact, here);
        // the exponent in 1..=0x7ffe (no tiny result, no overflow)
        self.a.sub_imm(false, X17, TOP, 1);
        self.a.mov_imm(false, P, 0x7ffd);
        self.a.cmp(false, X17, P);
        s.b19.push(self.a.bcond_fwd(Cond::Hi));
        // the 80-bit value: P = S, AD = sign << 15 | exponent; FR = its double
        self.a.mov(true, P, AD);
        self.a.ubfx(false, X17, LR, 1, 1);
        self.a.orr_lsl(false, AD, TOP, X17, 15);
        self.ext80_double(s);
        self.a.fmov_to_fp(true, FR, P);
        // nothing written before here
        let exact = self.a.tbz_fwd(false, LR, 0);
        s.b14.push(self.a.tbz_fwd(false, CS, 5));
        self.a.orr_imm(false, CS, CS, SW_PE);
        let here = self.a.pos();
        self.a.fix_tbz(exact, here);
        self.a.bfi(false, CS, TAGS, 16 + 9, 1);
        // kept unless S's 11 bits below the double's are zero; else none kept for ST(dst)
        self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
        self.phys(P, dst);
        self.a.fmov_from_fp(true, X17, FE);
        assert!(self.a.tst_imm(true, X17, 0x7ff));
        let plain = self.a.bcond_fwd(Cond::Eq);
        self.a.add_imm(true, TAGS, ST, off::X87 + x87off::EXACT_M);
        self.a.str_reg(8, X17, TAGS, P, true);
        self.a.fmov_from_fp(false, X17, FT);
        self.a.add_imm(true, TAGS, ST, off::X87 + x87off::EXACT_SE);
        self.a.str_reg(2, X17, TAGS, P, true);
        self.exact_mask(P, 1, true);
        let kept = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(plain, here);
        self.exact_mask(P, 0, false);
        let here = self.a.pos();
        self.a.fix_bcond(kept, here);
        self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        let at = self.a.pos();
        self.a.b(at, end);
    }

    /// The slow path when one of these ST(i) has a kept value (any exact_mask bit of its
    /// physical register). Sets no flags (NZCV kept). Scratch AD, X17.
    fn kept_slow(&mut self, sts: &[u32], s: &mut Slow) {
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let none = self.a.cbz_fwd(false, false, X17);
        for &i in sts {
            self.phys(AD, i);
            self.a.lsrv(false, AD, X17, AD);
            s.b14.push(self.a.tbz_fwd(true, AD, 0));
            s.b14.push(self.a.tbz_fwd(true, AD, 8));
        }
        let here = self.a.pos();
        self.a.fix_bcond(none, here);
    }

    /// v = ST(`i`) (physical register `p`): its copy in v24..v31 when one is valid
    /// (`Config::x87_vcache`), else from the state.
    fn ld_sti(&mut self, v: V, p: R, i: u32) {
        let slot = (self.x87_off as u32 + i) & 7;
        if self.x87_vc_on && self.x87_vc >> slot & 1 != 0 {
            self.a.fmov_d(v, 24 + slot as V);
        } else {
            self.ld_st(v, p);
        }
    }

    /// `v` was stored to ST(`i`) of the instruction's entry stack (-1: the pushed register):
    /// its copy too (`Config::x87_vcache`).
    fn vc_put(&mut self, v: V, i: i32) {
        if !self.x87_vc_on {
            return;
        }
        let slot = (self.x87_off as i32 + i).rem_euclid(8) as u8;
        self.a.fmov_d(24 + slot as V, v);
        self.x87_vc |= 1 << slot;
    }

    fn ld_st(&mut self, v: V, p: R) {
        self.a.add_lsl(true, X17, ST, p, 3);
        self.a.vldr(8, v, X17, off::X87 + x87off::ST);
    }

    fn st_st(&mut self, v: V, p: R) {
        self.a.add_lsl(true, X17, ST, p, 3);
        self.a.vstr(8, v, X17, off::X87 + x87off::ST);
    }

    fn set_tag(&mut self, p: R, valid: bool) {
        self.a.mov_imm(false, X17, 1);
        self.a.lslv(false, X17, X17, p);
        if valid {
            self.a.orr(false, TAGS, TAGS, X17);
        } else {
            self.a.bic(false, TAGS, TAGS, X17);
        }
    }

    /// Clear both exact-value bits of physical register `p`, then (if `set`) set `bits << p`.
    fn exact_mask(&mut self, p: R, bits: u32, set: bool) {
        self.a.ldr_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        self.a.mov_imm(false, X17, 0x101);
        self.a.lslv(false, X17, X17, p);
        self.a.bic(false, AD, AD, X17);
        if set {
            self.a.mov_imm(false, X17, bits as u64);
            self.a.lslv(false, X17, X17, p);
            self.a.orr(false, AD, AD, X17);
        }
        self.a.str_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
    }

    fn set_top(&mut self, t: R) {
        self.a.str_uoff(4, t, ST, off::X87 + x87off::TOP);
        self.a.bfi(false, CS, t, 16 + 11, 3);
    }

    fn c1(&mut self, on: bool) {
        if on {
            self.a.orr_imm(false, CS, CS, SW_C1);
        } else {
            self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
        }
    }

    /// Push `v` (P = the new top afterwards).
    fn push(&mut self, v: V, s: &mut Slow) {
        self.phys(P, 7);
        self.need(P, false, s);
        self.push_at_p(v, s);
    }

    /// Push `v` when ST(7) was checked empty before the instruction changed anything (P = the
    /// new top afterwards).
    fn push_unchecked(&mut self, v: V, s: &mut Slow) {
        self.phys(P, 7);
        self.push_at_p(v, s);
    }

    fn push_at_p(&mut self, v: V, s: &mut Slow) {
        self.st_st(v, P);
        self.set_tag(P, true);
        self.set_top(P);
        self.x87_top_stale = true;
        self.c1(false);
        // the new top's kept value goes (any kept value: out of line)
        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
        let kept = self.a.cbz_fwd(false, true, X17);
        self.cold_here(s, vec![kept], ColdKind::ClearExact(P));
    }

    fn pop(&mut self) {
        self.set_tag(TOP, false);
        self.a.add_imm(false, TOP, TOP, 1);
        self.a.and_imm(false, TOP, TOP, 7);
        self.set_top(TOP);
    }

    /// `Config::x87_fpcr_free`: per-op code emitted outside the x87 zone, under the guest's FPCR.
    fn fpcr_free_here(&self) -> bool {
        self.cfg.x87_fpcr_free && !self.x87z
    }

    /// `Config::x87_fpcr_free`: the NaN screen of FA's bits in P as an integer test (an
    /// all-ones exponent goes out of line, [`ColdKind::StNanBits`], back to the next word).
    fn nan_bits(&mut self, s: &mut Slow) {
        self.a.ubfx(true, X17, P, 52, 11);
        self.a.cmp_imm(false, X17, 0x7ff);
        let nan = self.a.bcond_fwd(Cond::Eq);
        let back = self.a.pos();
        s.cold.push(Cold {
            at: vec![nan],
            back,
            what: ColdKind::StNanBits,
        });
    }

    /// `Config::x87_fpcr_free`: block instruction `k` (`i`), met while the x87 zone
    /// is closed, opens none: a form whose fast path computes nothing (FLD/FST/FSTP m64, FLD
    /// ST(i), FST/FSTP ST(i), FXCH), outside every planned, deferred or screened run.
    pub(super) fn x87_fpcr_free(&self, k: usize, i: &Inst) -> bool {
        let Op::X87(code) = i.op else { return false };
        if !self.cfg.x87_fpcr_free
            || self.defer.is_some()
            || self.x87_scr.is_some()
            || self.x87_f64_runs.iter().any(|&(a, b)| a <= k && k < b)
        {
            return false;
        }
        let mem = matches!(i.ops[0], Operand::Mem(_));
        matches!(
            classify(code),
            Some(Kind::LdF(8) | Kind::StF(8, _)) if mem
        ) || matches!(
            classify(code),
            Some(Kind::LdSt(_) | Kind::StSt(..) | Kind::Fxch(_))
        )
    }

    /// `v` = the m32/m64 float whose bits are in `bits`, tested in integer registers first: an
    /// exponent field of zero or all ones (zeros, denormals, infinities, NaNs) goes out of
    /// line ([`ColdKind::MemEdge`]) before any FP instruction sees the value: a signalling NaN
    /// takes the slow path there (FCVT or FCMP of one would raise the host's IOC, which is
    /// MXCSR.IE while generated code runs; emu-3 review), a denormal raises DE (masked, else
    /// the slow path; none when ST(`other`) is a NaN, as the interpreter); quiet NaNs,
    /// infinities and zeros continue. Four instructions on the fast path, as the FCMP and DE
    /// tests they replace. Scratch X17.
    fn load_mem_float(&mut self, n: u8, v: V, bits: R, other: Option<u32>, s: &mut Slow) {
        let sf = n == 8;
        if sf {
            self.a.ubfx(true, X17, bits, 52, 11);
        } else {
            self.a.ubfx(false, X17, bits, 23, 8);
        }
        self.a.sub_imm(false, X17, X17, 1);
        self.a.cmp_imm(false, X17, if sf { 0x7fe } else { 0xfe });
        let at = self.a.bcond_fwd(Cond::Hs);
        self.cold_here(s, vec![at], ColdKind::MemEdge(bits, n, other));
        if sf {
            self.a.fmov_to_fp(true, v, bits);
        } else {
            self.a.fmov_to_fp(false, v, bits);
            // (a quiet NaN keeps its sign and payload's upper bits: FPCR.DN is clear)
            self.a.fcvt_ds(v, v);
        }
    }

    /// The slow path when `v` is a signalling NaN, tested in integer registers (no host flag).
    /// Scratch AD, X17.
    fn no_snan(&mut self, v: V, s: &mut Slow) {
        self.a.fmov_from_fp(true, X17, v);
        self.a.ubfx(true, AD, X17, 52, 11);
        self.a.cmp_imm(false, AD, 0x7ff);
        let num = self.a.bcond_fwd(Cond::Ne);
        self.a.lsl_imm(true, AD, X17, 12);
        let inf = self.a.cbz_fwd(true, false, AD);
        s.b14.push(self.a.tbz_fwd(false, X17, 51));
        let here = self.a.pos();
        self.a.fix_bcond(num, here);
        self.a.fix_bcond(inf, here);
    }

    /// FR = x87's result for NaN operands FA (a, the destination) and FB (b), at least one a
    /// NaN (crate::x87::nan_op): the NaN, or of two the one with the larger significand
    /// below the quiet bit (a on a tie). Signalling NaNs (IE) take the slow path, so the
    /// result needs no quieting. Scratch AD, X17.
    fn nan_result(&mut self, s: &mut Slow) {
        self.no_snan(FA, s);
        self.no_snan(FB, s);
        self.a.fcmp_s(true, FA, FA);
        let b_only = self.a.bcond_fwd(Cond::Vc);
        self.a.fcmp_s(true, FB, FB);
        let a_only = self.a.bcond_fwd(Cond::Vc);
        self.a.fmov_from_fp(true, AD, FA);
        self.a.fmov_from_fp(true, X17, FB);
        self.a.lsl_imm(true, AD, AD, 13);
        self.a.lsl_imm(true, X17, X17, 13);
        self.a.cmp(true, X17, AD);
        let a_wins = self.a.bcond_fwd(Cond::Ls);
        let here = self.a.pos();
        self.a.fix_bcond(b_only, here);
        self.a.fmov_d(FR, FB);
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_bcond(a_only, here);
        self.a.fix_bcond(a_wins, here);
        self.a.fmov_d(FR, FA);
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
    }

    /// FPREM (`ieee` false: truncated quotient) / FPREM1 (rounded to nearest-even) of FA by
    /// FB into FR, C0/C3/C1 = the quotient's bits 2/1/0 and C2 cleared, exactly as
    /// crate::x87::fprem for normal operands whose exponents differ by less than 64 (the
    /// partial reduction above that, zeros, denormals, infinities, NaNs and a denormal result
    /// take the slow path). The 53-bit significands' remainder is computed in steps of at
    /// most 11 bits (UDIV + MSUB; the partial remainder stays below 2^64), the quotient's low
    /// bits kept along. Scratch AD, P, X17, TOP and TAGS (both reloaded at the end).
    fn prem(&mut self, ieee: bool, s: &mut Slow) {
        let (d, q) = (TOP, TAGS);
        self.a.fmov_from_fp(true, AD, FA);
        self.a.fmov_from_fp(true, P, FB);
        // biased exponents in 1..=2046 (normal, finite)
        self.a.ubfx(true, X17, AD, 52, 11);
        self.a.sub_imm(false, X17, X17, 1);
        self.a.cmp_imm(false, X17, 2045);
        s.b19.push(self.a.bcond_fwd(Cond::Hi));
        self.a.ubfx(true, d, P, 52, 11);
        self.a.sub_imm(false, d, d, 1);
        self.a.cmp_imm(false, d, 2045);
        s.b19.push(self.a.bcond_fwd(Cond::Hi));
        // d = the exponent difference (32-bit, signed)
        self.a.sub(false, d, X17, d);
        // the significands with their integer bit
        self.a.and_imm(true, AD, AD, (1 << 52) - 1);
        self.a.orr_imm(true, AD, AD, 1 << 52);
        self.a.and_imm(true, P, P, (1 << 52) - 1);
        self.a.orr_imm(true, P, P, 1 << 52);
        self.a.mov_imm(false, q, 0);
        self.a.cmp_imm(false, d, 0);
        let below = self.a.bcond_fwd(Cond::Lt);
        self.a.cmp_imm(false, d, 63);
        s.b19.push(self.a.bcond_fwd(Cond::Gt));
        // r = (r << k) % b, q = (q << k) + (r << k) / b, k = min(d, 11), until d = 0
        let lp = self.a.pos();
        self.a.mov_imm(false, X17, 11);
        self.a.cmp_imm(false, d, 11);
        self.a.csel(false, X17, d, X17, Cond::Lt);
        self.a.lslv(true, AD, AD, X17);
        self.a.lslv(true, q, q, X17);
        self.a.sub(false, d, d, X17);
        self.a.udiv(true, X17, AD, P);
        self.a.msub(true, AD, X17, P, AD);
        self.a.add(true, q, q, X17);
        let again = self.a.cbz_fwd(false, true, d);
        self.a.fix_bcond(again, lp);
        let mut have_r = vec![self.a.bcond_fwd(Cond::Al)];
        // |a| < |b| (d < 0): the quotient is 0 and the remainder a, except FPREM1 with
        // d = -1: |a| may be above |b| / 2 (the significands compared against 2b's, at a's
        // exponent: d stays -1 and lowers the result's exponent by one)
        let here = self.a.pos();
        self.a.fix_bcond(below, here);
        if ieee {
            // (d is a 32-bit value)
            self.a.add_imm(false, X17, d, 1);
            let itself = self.a.cbz_fwd(false, true, X17);
            self.a.lsl_imm(true, P, P, 1);
            have_r.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(itself, here);
        }
        self.a.fmov_d(FR, FA);
        self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
        self.a.and(false, CS, CS, X17);
        let mut done = vec![self.a.bcond_fwd(Cond::Al)];
        let here = self.a.pos();
        for p in have_r {
            self.a.fix_bcond(p, here);
        }
        // AD = the remainder r < P (the divisor's significand, doubled for d = -1), q's low
        // bits, d = 0 or -1. FPREM1 rounds the quotient: 2r > P, or = P with q odd: q + 1,
        // r = P - r, and the sign flips (X17 = 1)
        self.a.mov_imm(false, X17, 0);
        if ieee {
            self.a.lsl_imm(true, X17, AD, 1);
            self.a.cmp(true, X17, P);
            self.a.mov_imm(false, X17, 0);
            let keep = self.a.bcond_fwd(Cond::Lo);
            let up = self.a.bcond_fwd(Cond::Hi);
            let even = self.a.tbz_fwd(false, q, 0);
            let here = self.a.pos();
            self.a.fix_bcond(up, here);
            self.a.add_imm(true, q, q, 1);
            self.a.sub(true, AD, P, AD);
            self.a.mov_imm(false, X17, 1);
            let here = self.a.pos();
            self.a.fix_bcond(keep, here);
            self.a.fix_tbz(even, here);
        }
        // X17 = the result's sign bit: a's, flipped
        self.a.fmov_from_fp(true, P, FA);
        self.a.lsr_imm(true, P, P, 63);
        self.a.eor(false, X17, X17, P);
        self.a.lsl_imm(true, X17, X17, 63);
        // C1 = q bit 0, C3 = bit 1, C0 = bit 2, C2 = 0
        self.a.mov_imm(false, P, !(0x4700u64 << 16) & 0xffff_ffff);
        self.a.and(false, CS, CS, P);
        self.a.bfi(false, CS, q, 16 + 9, 1);
        self.a.lsr_imm(true, q, q, 1);
        self.a.bfi(false, CS, q, 16 + 14, 1);
        self.a.lsr_imm(true, q, q, 1);
        self.a.bfi(false, CS, q, 16 + 8, 1);
        // the result r * 2^(b's exponent + d - 1075): zero, or normal (else the slow path)
        let zero = self.a.cbz_fwd(true, false, AD);
        self.a.clz(true, P, AD);
        self.a.fmov_from_fp(true, q, FB);
        self.a.ubfx(true, q, q, 52, 11);
        self.a.add(false, q, q, d);
        self.a.add_imm(false, q, q, 11);
        self.a.sub(false, q, q, P);
        self.a.cmp_imm(false, q, 1);
        s.b19.push(self.a.bcond_fwd(Cond::Lt));
        self.a.sub_imm(false, P, P, 11);
        self.a.lslv(true, AD, AD, P);
        self.a.sub_imm(false, q, q, 1);
        self.a.add_lsl(true, AD, AD, q, 52);
        self.a.orr(true, AD, AD, X17);
        self.a.fmov_to_fp(true, FR, AD);
        done.push(self.a.bcond_fwd(Cond::Al));
        let here = self.a.pos();
        self.a.fix_bcond(zero, here);
        self.a.fmov_to_fp(true, FR, X17);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
        self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
        self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
    }

    /// FR = FA op FB (x87 operand order `kind`, destination ST(`dst`), whose physical register
    /// P holds and keeps), with C1 and PE as `crate::x87::arith`; `de`: FB is an m32/m64
    /// operand of that size (DE when denormal and FA is not a NaN).
    ///
    /// Special operands as the interpreter (one game's i386 code: 0.7 M FMUL/FADDP/FMULP with an
    /// infinite operand a minute went to the helper, x86-emulator.md 10.25): quiet NaNs give
    /// x87's NaN ([`Tr::nan_result`]); an infinite operand gives the host's result, exact (no
    /// PE, C1 cleared) unless invalid (inf - inf, inf * 0, inf / inf: the slow path); a
    /// finite nonzero dividend over zero raises ZE (masked, else the slow path). A finite
    /// result beyond the double range is no overflow in the x87's 15-bit exponent range: the
    /// slow path (the interpreter keeps the exact value). An inexact result under 64-bit
    /// precision or with PE unmasked: the slow path ([`Tr::inexact_checks`]); directed
    /// rounding: [`Tr::directed`].
    fn arith(&mut self, kind: u8, dst: u32, s: &mut Slow) {
        let (x, y) = if matches!(kind, 5 | 7) {
            (FB, FA)
        } else {
            (FA, FB)
        };
        let first = s.cold.len();
        // (`Config::x87_screen_run`, a run's first pass: no screens below; the host's FPSR
        // flags the cases they take, checked at the run's end, translate/x87run.rs)
        let scr = self.x87_scr.is_some();
        // (`Config::x87_window`: one test of the result's exponent field against a window
        // that also keeps every later rounding finite replaces the tiny-result and overflow
        // screens)
        let window = !scr && self.cfg.x87_window;
        // Screen operands outside the host-safe range (and NaNs/infinities) to [`ColdKind::ArWide`]
        // so the fast op (and TwoSum for add/sub) cannot raise host OFC/UFC (MXCSR.OE/UE): add/sub
        // needs max(|a|, |b|) < 2^1023 (finite out-of-range takes the slow path directly so
        // TwoSum's `bb = r - x` cannot overflow); mul/div needs min(|a|, |b|) >= 2^-511 and
        // max(|a|, |b|) < 2^511 (product or quotient in (2^-1022, 2^1022); finite out-of-range
        // wraps the host op in MRS/MSR FPSR, dropping OFC/UFC while keeping IXC as the fast path,
        // and rejoins at `after_op`). CMHI + BIT computes max/min as unsigned bit patterns without
        // touching FPSR (FMAX would raise IOC for quiet NaNs in x86-64 compatibility mode,
        // signalling NaNs took the helper at `no_exact` or `MemEdge`).
        let wide_idx = if !scr {
            let add_sub = matches!(kind, 0 | 4 | 5);
            self.a.fabs_d(FT, FA);
            self.a.fabs_d(FU, FB);
            self.a.cmhi_v(3, FE, FU, FT);
            if add_sub {
                self.a.bit(FT, FU, FE);
            } else {
                // FU = min(|a|, |b|), FT = max(|a|, |b|)
                self.a.bit(FU, FT, FE);
                self.a.fabs_d(FR, FB);
                self.a.bit(FT, FR, FE);
            }
            let hi = if add_sub {
                (1023u64 + 1023) << 52
            } else {
                (1023u64 + 511) << 52
            };
            self.a.mov_imm(true, X17, hi);
            self.a.fmov_to_fp(true, FE, X17);
            self.a.fcmp_s(true, FT, FE);
            let mut wide = vec![self.a.bcond_fwd(Cond::Hs)];
            if !add_sub {
                self.a.mov_imm(true, X17, (1023u64 - 511) << 52);
                self.a.fmov_to_fp(true, FE, X17);
                self.a.fcmp_s(true, FU, FE);
                wide.push(self.a.bcond_fwd(Cond::Lo));
            }
            let rejoin = (!add_sub).then_some((self.a.pos(), 0));
            s.cold.push(Cold {
                at: wide,
                back: 0,
                what: ColdKind::ArWide(kind, x, y, rejoin),
            });
            (!add_sub).then_some(s.cold.len() - 1)
        } else {
            None
        };
        let mut sum = None;
        if !scr && !matches!(kind, 0 | 4 | 5) && !(window && kind == 1) {
            self.a.mov_imm(true, X17, SMALL_BITS);
        }
        let mut after_op = 0;
        match kind {
            0 | 4 | 5 => {
                if kind == 0 {
                    self.a.fadd_s(true, FR, x, y);
                } else {
                    self.a.fsub_s(true, FR, x, y);
                    self.a.fneg_d(FT, y);
                }
                // an overflowed sum to the slow path before TwoSum, whose inf - inf would
                // raise the host's IOC (MXCSR.IE; emu-next delta review)
                if !scr {
                    self.a.fmov_from_fp(true, AD, FR);
                    self.a.ubfx(true, AD, AD, 52, 11);
                    // (x87_window: from 2^1023 too, so that no rounding below reaches
                    // infinity and no overflow test follows)
                    if window {
                        self.a.cmp_imm(false, AD, 0x7fe);
                        s.b19.push(self.a.bcond_fwd(Cond::Hs));
                    } else {
                        self.a.cmp_imm(false, AD, 0x7ff);
                        s.b19.push(self.a.bcond_fwd(Cond::Eq));
                    }
                }
                let yy = if kind == 0 { y } else { FT };
                sum = Some((x, yy));
                // TwoSum: err = (x - (r - bb)) + (yy - bb), bb = r - x
                self.a.fsub_s(true, FE, FR, x); // bb
                self.a.fsub_s(true, FU, FR, FE); // r - bb
                self.a.fsub_s(true, FU, x, FU); // x - (r - bb)
                self.a.fsub_s(true, FE, yy, FE); // yy - bb
                self.a.fadd_s(true, FE, FU, FE); // err
            }
            1 => {
                self.a.fmul_s(true, FR, x, y);
                after_op = self.a.pos();
                // |r| >= SMALL, or (out of line) an exact zero from a zero operand; x87_window:
                // also |r| < 2^1023 (the field minus 123 below 0x7fe - 123, unsigned), an
                // overflow going out of line too
                if window {
                    self.window(AD, FR);
                    let out = self.a.bcond_fwd(Cond::Hs);
                    self.cold_here(s, vec![out], ColdKind::MulTiny(x, y));
                } else if !scr {
                    self.a.fmov_to_fp(true, FT, X17);
                    self.a.fabs_d(FE, FR);
                    self.a.fcmp_s(true, FE, FT);
                    let tiny = self.a.bcond_fwd(Cond::Lt);
                    self.cold_here(s, vec![tiny], ColdKind::MulTiny(x, y));
                }
                self.a.fnmsub_d(FE, x, y, FR); // x*y - r
            }
            _ => {
                if !scr {
                    self.a.fcmp_zero(true, y);
                    let z = self.a.bcond_fwd(Cond::Eq);
                    s.cold.push(Cold {
                        at: vec![z],
                        back: 0,
                        what: ColdKind::Zdiv(x, y),
                    });
                }
                self.a.fdiv_s(true, FR, x, y);
                after_op = self.a.pos();
                if !scr {
                    self.a.fmov_to_fp(true, FT, X17);
                    // x == 0: r = 0 exactly; else |x| and |r| >= SMALL
                    self.a.fcmp_zero(true, x);
                    let zero = self.a.bcond_fwd(Cond::Eq);
                    self.a.fabs_d(FE, x);
                    self.a.fcmp_s(true, FE, FT);
                    s.b19.push(self.a.bcond_fwd(Cond::Lt));
                    if window {
                        self.window(AD, FR);
                        s.b19.push(self.a.bcond_fwd(Cond::Hs));
                    } else {
                        self.a.fabs_d(FE, FR);
                        self.a.fcmp_s(true, FE, FT);
                        s.b19.push(self.a.bcond_fwd(Cond::Lt));
                    }
                    let here = self.a.pos();
                    self.a.fix_bcond(zero, here);
                }
                self.a.fmsub_d(FE, FR, y, x); // x - r*y
                // the error's sign relative to r flips with y's sign: fold it into FE
                self.a.fmov_from_fp(true, AD, y);
                self.a.and_imm(true, AD, AD, 1 << 63);
                self.a.fmov_from_fp(true, X17, FE);
                self.a.eor(true, X17, X17, AD);
                self.a.fmov_to_fp(true, FE, X17);
            }
        }
        if let Some(i) = wide_idx
            && let ColdKind::ArWide(.., Some((_, after))) = &mut s.cold[i].what
        {
            *after = after_op;
        }
        // (a first pass: FCMPE raises IOC for a NaN residual, which a NaN or infinite operand
        // leaves, before rounding and RC can change FE)
        if scr {
            self.a.fcmpe_zero(true, FE);
        }
        self.round24(s);
        // overflow (an infinite result of finite operands; no NaN here), tested without a
        // host FP flag: the slow path (x87_window: excluded before)
        if !scr && !window {
            self.a.fmov_from_fp(true, X17, FR);
            self.a.ubfx(true, X17, X17, 52, 11);
            self.a.cmp_imm(false, X17, 0x7ff);
            s.b19.push(self.a.bcond_fwd(Cond::Eq));
        }
        self.directed(dst, sum, s);
        // C1 = rounded up = err and r of opposite signs; PE when inexact.
        // (`Config::x87_pe_sticky`, the next instruction replacing C1: an exact result leaves
        // it; an inexact one with SW.PE set, PE masked and 24- or 53-bit precision changes
        // nothing)
        let mut sticky = None;
        if !self.x87_c1_dead {
            self.c1(false);
        }
        self.a.fcmp_zero(true, FE);
        let exact = self.a.bcond_fwd(Cond::Eq);
        if self.x87_c1_dead {
            let mut full = Vec::new();
            if !self.cfg.x87_reduced {
                full.push(self.a.tbz_fwd(true, CS, 8));
            }
            full.push(self.a.tbz_fwd(false, CS, 16 + 5));
            full.push(self.a.tbz_fwd(false, CS, 5));
            sticky = Some(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            for p in full {
                self.a.fix_tbz(p, here);
            }
        }
        if self.cfg.x87_reduced || (matches!(kind, 6 | 7) && !self.cfg.x87_kept) {
            self.inexact_checks(s);
        } else {
            // 64-bit precision (or the reserved 01): the 64-bit result out of line (some
            // games run at PC = 64: 0.27 M FMUL/FADDP/FMULP a run went to
            // the helper, x86-emulator.md 10.28)
            let pc64 = self.a.tbz_fwd(true, CS, 8);
            s.cold.push(Cold {
                at: vec![pc64],
                back: 0,
                what: ColdKind::Pc64(kind, dst, x, y),
            });
            s.b14.push(self.a.tbz_fwd(false, CS, 5));
        }
        self.a.orr_imm(false, CS, CS, SW_PE);
        self.a.fmov_from_fp(true, AD, FE);
        self.a.fmov_from_fp(true, X17, FR);
        self.a.eor(true, X17, X17, AD);
        self.a.lsr_imm(true, X17, X17, 63);
        self.a.bfi(false, CS, X17, 16 + 9, 1);
        let here = self.a.pos();
        self.a.fix_bcond(exact, here);
        if let Some(p) = sticky {
            self.a.fix_bcond(p, here);
        }
        // the arithmetic's out-of-line cases that produce the result continue here (the others
        // where they left)
        for c in &mut s.cold[first..] {
            if c.back == 0 {
                c.back = here;
            }
        }
    }

    /// FADD/FSUB/FMUL (`kind` as [`Tr::arith`]) of the doubles `x` and `y` under 64-bit
    /// precision whose result is inexact at 53 bits: the exact result rounded to 64 bits by RC
    /// (crate::x87::finish at PC = 64), FR its double (crate::x87::ext80_to_f64) and the 80-bit
    /// value kept for ST(`dst`) unless the double holds it (crate::x87::set_raw); PE (unmasked:
    /// the slow path) when inexact, C1 when rounded up in magnitude. The exact result is FR + FE
    /// again (TwoSum, or the FMA residual), |V| = |FR| + FE' with FE' = FE signed as FR, and
    /// FE' * 2^(1086 - e) = F (e: FR's exponent field) is that sum's part below FR in units of
    /// 2^-11 of FR's ulp: S = M * 2^11 + floor(F) is the 64-bit significand truncated (M: FR's
    /// 53-bit one) and F - floor(F) in [0, 1] the fraction below it (FR a power of two with a
    /// negative error: one bit more, below). The slow path: FR below 2^-959 (e < 64), F zero
    /// (FE scaled below the double range), and results ext80_double declines. Ends with P = ST(dst)'s
    /// physical register; scratch AD, X17, TOP and TAGS (reloaded), FT, FU, FE.
    fn pc64_cold(&mut self, kind: u8, dst: u32, x: V, y: V, s: &mut Slow) {
        match kind {
            0 | 4 | 5 => {
                let yy = if kind == 0 {
                    self.a.fadd_s(true, FR, x, y);
                    y
                } else {
                    self.a.fsub_s(true, FR, x, y);
                    self.a.fneg_d(FT, y);
                    FT
                };
                self.a.fsub_s(true, FE, FR, x);
                self.a.fsub_s(true, FU, FR, FE);
                self.a.fsub_s(true, FU, x, FU);
                self.a.fsub_s(true, FE, yy, FE);
                self.a.fadd_s(true, FE, FU, FE);
            }
            1 => {
                self.a.fmul_s(true, FR, x, y);
                self.a.fnmsub_d(FE, x, y, FR);
            }
            // (`Config::x87_kept`) FDIV/FDIVR: the remainder x - FR y (exact by the FMA) over y;
            // FSQRT (8): (x - FR^2) / 2FR; both within 2^-52 of the exact residual
            6 | 7 => {
                self.a.fdiv_s(true, FR, x, y);
                self.a.fmsub_d(FE, FR, y, x);
                self.a.fdiv_s(true, FE, FE, y);
            }
            _ => {
                self.a.fsqrt_s(true, FR, x);
                self.a.fmsub_d(FE, FR, FR, x);
                self.a.fadd_s(true, FT, FR, FR);
                self.a.fdiv_s(true, FE, FE, FT);
            }
        }
        self.pc64_keep(dst, kind >= 6, s);
    }

    /// [`Tr::pc64_cold`]'s rounding of the exact result FR + FE (FE: the error-free transform's
    /// residual, |FE| at most half FR's ulp) to 64 bits by RC, with PE and C1, FR = the result's
    /// double and the 80-bit value kept for ST(`dst`) unless the double holds it. Also the
    /// double runs' write-back under 64-bit precision (translate/x87f64.rs, `Config::x87_pc64`):
    /// ST(`dst`) there is relative to the TOP in memory. Same scratch as `pc64_cold`.
    pub(super) fn pc64_keep(&mut self, dst: u32, approx: bool, s: &mut Slow) {
        // X17 = FR's bits, AD = its exponent field (>= 64)
        self.a.fmov_from_fp(true, X17, FR);
        self.a.ubfx(true, AD, X17, 52, 11);
        self.a.cmp_imm(false, AD, 64);
        s.b19.push(self.a.bcond_fwd(Cond::Lo));
        // F = FE' * 2^(1086 - e) (FU), exact
        self.a.movz(false, P, 2109, 0);
        self.a.sub(false, P, P, AD);
        self.a.lsl_imm(true, P, P, 52);
        self.a.fmov_to_fp(true, FT, P);
        self.a.fmov_from_fp(true, P, FE);
        // F's exponent field (FE's + 1086 - e) at least 1, tested in integers: a tiny error of
        // a sum (1e300 + 1e-300) would underflow the scaling, raising the host's UFC/IXC
        // (MXCSR.UE/PE) before the slow path (review finding)
        self.a.ubfx(true, TOP, P, 52, 11);
        self.a.add_imm(false, TOP, TOP, 1085);
        self.a.cmp(false, TOP, AD);
        s.b19.push(self.a.bcond_fwd(Cond::Lo));
        self.a.and_imm(true, TOP, X17, 1 << 63);
        self.a.eor(true, P, P, TOP);
        self.a.fmov_to_fp(true, FU, P);
        self.a.fmul_s(true, FU, FU, FT);
        self.a.fcmp_zero(true, FU);
        s.b19.push(self.a.bcond_fwd(Cond::Eq));
        self.a.fmov_d(FE, FU);
        // floor(F) (TOP), the fraction (FU); S = M << 11 + floor(F) (TAGS)
        self.a.frintm_d(FT, FU);
        self.a.fsub_s(true, FU, FU, FT);
        self.a.fcvt_i64(true, true, TOP, FT);
        self.a.lsl_imm(true, TAGS, X17, 12);
        self.a.lsr_imm(true, TAGS, TAGS, 1);
        self.a.orr_imm(true, TAGS, TAGS, 1 << 63);
        self.a.add(true, TAGS, TAGS, TOP);
        // S below 2^63: FR a power of two (M = 2^52) and the error negative: the value lies in
        // the binade below, one more bit of F counts: S = 2^64 + floor(2F) (wrapping), the
        // fraction 2F - floor(2F), the exponent one less (in X17's FR bits)
        let pow2 = self.a.tbz_fwd(false, TAGS, 63);
        let round = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        self.a.fix_tbz(pow2, here);
        self.a.fadd_s(true, FU, FE, FE);
        self.a.frintm_d(FT, FU);
        self.a.fsub_s(true, FU, FU, FT);
        self.a.fcvt_i64(true, true, TAGS, FT);
        self.a.mov_imm(true, AD, 1 << 52);
        self.a.sub(true, X17, X17, AD);
        let here = self.a.pos();
        self.a.fix_bcond(round, here);
        if approx {
            // FE within 2^-52 of the exact residual: the fraction within 2^-41 of the exact
            // one (|F| < 2^11, doubled in the binade below); certain unless within 2^-36 of
            // 0, 1/2 or 1 (a 64-bit quotient or root is never that close to a boundary
            // without lying on it, which the slow path decides)
            self.a.fmov_d_imm(FT, 0x60);
            self.a.fsub_s(true, FE, FU, FT);
            self.a.fabs_d(FE, FE);
            self.a.mov_imm(true, P, 2f64.powi(-36).to_bits());
            self.a.fmov_to_fp(true, FT, P);
            self.a.fcmp_s(true, FE, FT);
            s.b19.push(self.a.bcond_fwd(Cond::Ls));
            self.a.mov_imm(true, P, (0.5 - 2f64.powi(-36)).to_bits());
            self.a.fmov_to_fp(true, FT, P);
            self.a.fcmp_s(true, FE, FT);
            s.b19.push(self.a.bcond_fwd(Cond::Hs));
        }
        // inexact: PE (unmasked: the slow path), S rounded up by RC (TOP = 1): nearest when
        // the fraction is above 1/2, or 1/2 and S odd; down when negative; up when positive
        self.a.fcmp_zero(true, FU);
        let exact = self.a.bcond_fwd(Cond::Eq);
        s.b14.push(self.a.tbz_fwd(false, CS, 5));
        self.a.orr_imm(false, CS, CS, SW_PE);
        self.a.ubfx(false, P, CS, 10, 2);
        self.a.fmov_d_imm(FT, 0x60);
        self.a.fcmp_s(true, FU, FT);
        self.a.cset(false, TOP, Cond::Gt);
        self.a.and_imm(false, AD, TAGS, 1);
        self.a.csel(false, TOP, AD, TOP, Cond::Eq);
        self.a.lsr_imm(true, AD, X17, 63);
        self.a.cmp_imm(false, P, 1);
        self.a.csel(false, TOP, AD, TOP, Cond::Eq);
        self.a.eor_imm(false, AD, AD, 1);
        self.a.cmp_imm(false, P, 2);
        self.a.csel(false, TOP, AD, TOP, Cond::Eq);
        self.a.cmp_imm(false, P, 3);
        self.a.csel(false, TOP, ZR, TOP, Cond::Eq);
        self.a.add(true, TAGS, TAGS, TOP);
        self.a.bfi(false, CS, TOP, 16 + 9, 1);
        // all ones rounded up (just below a power of two): 2^63, the exponent one higher
        let nz = self.a.cbz_fwd(true, true, TAGS);
        self.a.mov_imm(true, TAGS, 1 << 63);
        self.a.mov_imm(true, AD, 1 << 52);
        self.a.add(true, X17, X17, AD);
        let here = self.a.pos();
        self.a.fix_bcond(nz, here);
        let here = self.a.pos();
        self.a.fix_bcond(exact, here);
        // the 80-bit value: S, sign << 15 | (e + 16383 - 1023); FR = its double (P), FE = S and
        // FT = the sign/exponent word after ext80_double
        self.a.ubfx(true, AD, X17, 52, 11);
        for k in [4095, 4095, 4095, 3075] {
            self.a.add_imm(false, AD, AD, k);
        }
        self.a.lsr_imm(true, X17, X17, 63);
        self.a.orr_lsl(false, AD, AD, X17, 15);
        self.a.mov(true, P, TAGS);
        self.ext80_double(s);
        self.a.fmov_to_fp(true, FR, P);
        // kept unless S's 11 bits below the double's are zero
        self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
        self.phys(P, dst);
        self.a.fmov_from_fp(true, X17, FE);
        self.a.tst_imm(true, X17, 0x7ff);
        let plain = self.a.bcond_fwd(Cond::Eq);
        self.a.add_imm(true, TAGS, ST, off::X87 + x87off::EXACT_M);
        self.a.str_reg(8, X17, TAGS, P, true);
        self.a.fmov_from_fp(false, X17, FT);
        self.a.add_imm(true, TAGS, ST, off::X87 + x87off::EXACT_SE);
        self.a.str_reg(2, X17, TAGS, P, true);
        self.exact_mask(P, 1, true);
        let here = self.a.pos();
        self.a.fix_bcond(plain, here);
        self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
    }

    /// Emit an instruction's out-of-line cases (from [`Tr::x87_tails`], before its slow path,
    /// to which they may branch through `s`). Each ends with a B back into the fast path.
    fn cold(&mut self, cold: Vec<Cold>, s: &mut Slow) {
        for c in cold {
            let here = self.a.pos();
            for p in &c.at {
                self.a.fix_any(*p, here);
            }
            match c.what {
                ColdKind::MemEdge(bits, n, other) => {
                    let sf = n == 8;
                    self.a.cmp_imm(false, X17, if sf { 0x7fe } else { 0xfe });
                    let low = self.a.bcond_fwd(Cond::Ne);
                    // an infinity or a quiet NaN continues; a signalling NaN: the slow path
                    self.a.lsl_imm(sf, X17, bits, if sf { 12 } else { 9 });
                    let inf = self.a.cbz_fwd(sf, false, X17);
                    self.a.fix_bcond(inf, c.back);
                    s.b14
                        .push(self.a.tbz_fwd(false, bits, if sf { 51 } else { 22 }));
                    let at = self.a.pos();
                    self.a.b(at, c.back);
                    // a zero continues; next to a NaN no DE; else DE (masked only)
                    let here = self.a.pos();
                    self.a.fix_bcond(low, here);
                    self.a.lsl_imm(sf, X17, bits, 1);
                    let zero = self.a.cbz_fwd(sf, false, X17);
                    self.a.fix_bcond(zero, c.back);
                    if let Some(o) = other {
                        // (in integers: the register may be empty, its stale double a
                        // signalling NaN whose FCMP would raise IOC; review finding)
                        self.phys(AD, o);
                        self.a.add_lsl(true, AD, ST, AD, 3);
                        self.a.ldr_uoff(8, AD, AD, off::X87 + x87off::ST);
                        self.a.lsl_imm(true, AD, AD, 1);
                        self.a.mov_imm(true, X17, 0xffe0_0000_0000_0000);
                        self.a.cmp(true, AD, X17);
                        let at = self.a.pos();
                        self.a.bcond(Cond::Hi, at, c.back);
                    }
                    s.b14.push(self.a.tbz_fwd(false, CS, 1));
                    self.a.orr_imm(false, CS, CS, SW_DE);
                }
                ColdKind::ArWide(kind, x, y, rejoin) => {
                    // FT holds max(|a|, |b|): >= +inf or unordered -> NaN/infinite handling.
                    self.a.mov_imm(true, X17, f64::INFINITY.to_bits());
                    self.a.fmov_to_fp(true, FE, X17);
                    self.a.fcmp_s(true, FT, FE);
                    let finite = self.a.bcond_fwd(Cond::Lo);
                    self.a.fcmp_s(true, FA, FB);
                    let ordered = self.a.bcond_fwd(Cond::Vc);
                    self.nan_result(s);
                    self.c1(false);
                    let at = self.a.pos();
                    self.a.b(at, c.back);
                    let here = self.a.pos();
                    self.a.fix_bcond(ordered, here);
                    // an infinite operand (DE for a denormal memory operand came at its load)
                    // (FPSR saved: an invalid operation's host IOC would be MXCSR.IE, which x86
                    // leaves alone; put back on that path, before the helper too)
                    self.a.mrs_fpsr(X17);
                    match kind {
                        0 => self.a.fadd_s(true, FR, x, y),
                        4 | 5 => self.a.fsub_s(true, FR, x, y),
                        1 => self.a.fmul_s(true, FR, x, y),
                        _ => self.a.fdiv_s(true, FR, x, y),
                    }
                    // invalid (inf - inf, inf * 0, inf / inf): IE and the real indefinite
                    // (x87::finish), IE masked only (one game: 55 K inf * 0 a minute)
                    self.c1(false);
                    self.a.fcmp_s(true, FR, FR);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Vc, at, c.back);
                    self.a.msr_fpsr(X17);
                    s.b14.push(self.a.tbz_fwd(false, CS, 0));
                    self.a.orr_imm(false, CS, CS, SW_IE);
                    self.a.mov_imm(true, X17, crate::x87::INDEFINITE.to_bits());
                    self.a.fmov_to_fp(true, FR, X17);
                    let at = self.a.pos();
                    self.a.b(at, c.back);
                    // Finite out-of-range operands.
                    let here = self.a.pos();
                    self.a.fix_bcond(finite, here);
                    let Some((resume, after_op)) = rejoin else {
                        // Add/sub (max(|a|, |b|) >= 2^1023, rare): take the slow path directly
                        // (rejoining after the op lets TwoSum's bb = r - x overflow into MXCSR,
                        // e.g. 2^1023 + (-DBL_MAX)).
                        s.b19.push(self.a.bcond_fwd(Cond::Al));
                        continue;
                    };
                    // Mul/div: a finite zero operand returns to `resume` without touching FPSR
                    // (0 * finite and 0 / finite are exact; y == 0 goes through Zdiv).
                    self.a.fcmp_zero(true, x);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, resume);
                    self.a.fcmp_zero(true, y);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, resume);
                    // Run the host op with FPSR saved and restored except for the op's IXC
                    // (bit 4, 0x10): drops host OFC/UFC (no MXCSR.OE/UE from a finite
                    // operation; IOC/DZC cannot occur with finite operands and nonzero
                    // divisor) while leaving PE as the fast path does. AD is scratch and free
                    // on every path to `after_op`. Rejoin after the fast op (FMA residuals are
                    // exact and cannot overflow).
                    self.a.mrs_fpsr(X17);
                    match kind {
                        1 => self.a.fmul_s(true, FR, x, y),
                        _ => self.a.fdiv_s(true, FR, x, y),
                    }
                    self.a.mrs_fpsr(AD);
                    assert!(self.a.and_imm(true, AD, AD, 0x10));
                    self.a.orr(true, X17, X17, AD);
                    self.a.msr_fpsr(X17);
                    if !(self.cfg.x87_window && kind == 1) {
                        self.a.mov_imm(true, X17, SMALL_BITS);
                    }
                    let at = self.a.pos();
                    self.a.b(at, after_op);
                    continue;
                }
                ColdKind::MulTiny(x, y) => {
                    self.a.fcmp_zero(true, x);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, c.back);
                    self.a.fcmp_zero(true, y);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, c.back);
                    s.b19.push(self.a.bcond_fwd(Cond::Al));
                }
                ColdKind::Zdiv(x, y) => {
                    // a finite dividend over zero: ZE and the infinity (ZE masked; 0 / 0 is
                    // invalid); build +-inf in integer registers so host FDIV does not raise
                    // DZC (MXCSR.ZE).
                    self.a.fcmp_zero(true, x);
                    s.b19.push(self.a.bcond_fwd(Cond::Eq));
                    s.b14.push(self.a.tbz_fwd(false, CS, 2));
                    self.a.orr_imm(false, CS, CS, SW_ZE);
                    self.a.fmov_from_fp(true, AD, x);
                    self.a.fmov_from_fp(true, X17, y);
                    self.a.eor(true, AD, AD, X17);
                    assert!(self.a.and_imm(true, AD, AD, 1 << 63));
                    assert!(self.a.orr_imm(true, AD, AD, 0x7ff0_0000_0000_0000));
                    self.a.fmov_to_fp(true, FR, AD);
                    self.c1(false);
                }
                ColdKind::ComUn(quiet, (regs, n)) => {
                    self.kept_slow(&regs[..n as usize], s);
                    self.no_snan(FA, s);
                    self.no_snan(FB, s);
                    if !quiet {
                        s.b14.push(self.a.tbz_fwd(false, CS, 0));
                        self.a.orr_imm(false, CS, CS, SW_IE);
                    }
                    self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
                    self.a.and(false, CS, CS, X17);
                    // (C3|C2|C0: not a logical immediate)
                    self.a.mov_imm(false, X17, 0x4500 << 16);
                    self.a.orr(false, CS, CS, X17);
                }
                ColdKind::ComiUn(quiet, (regs, n)) => {
                    self.kept_slow(&regs[..n as usize], s);
                    self.no_snan(FA, s);
                    self.no_snan(FB, s);
                    if !quiet {
                        s.b14.push(self.a.tbz_fwd(false, CS, 0));
                        self.a.orr_imm(false, CS, CS, SW_IE);
                    }
                    // (NZCV of the compare again for the flags that follow)
                    self.a.fcmp_s(true, FA, FB);
                }
                ColdKind::StNanBits => {
                    // an infinity (fraction zero) goes back; a NaN as StNan(false)
                    self.a.lsl_imm(true, X17, P, 12);
                    let nan = self.a.cbz_fwd(true, true, X17);
                    let at = self.a.pos();
                    self.a.b(at, c.back);
                    let here = self.a.pos();
                    self.a.fix_bcond(nan, here);
                    s.b14.push(self.a.tbz_fwd(false, P, 51));
                }
                ColdKind::StNan(m32) => {
                    self.a.fmov_from_fp(true, P, FA);
                    s.b14.push(self.a.tbz_fwd(false, P, 51));
                    if m32 {
                        self.a.fcvt_sd(FB, FA);
                        self.a.fmov_from_fp(false, P, FB);
                        self.c1(false);
                    }
                }
                ColdKind::KeptEq((regs, n)) => self.kept_eq(regs, n, s),
                ColdKind::StKept(m32, store) => {
                    self.st_kept(m32, c.back, store, s);
                    // (st_kept ends with its own branches)
                    continue;
                }
                ColdKind::KeptArith(kind, dst, src, end) => {
                    self.kept_arith(kind, dst, src, c.back, end, s);
                    continue;
                }
                ColdKind::NoExact(sts, n) => {
                    for &i in &sts[..n as usize] {
                        self.phys(AD, i);
                        self.a.lsrv(false, AD, X17, AD);
                        s.b14.push(self.a.tbz_fwd(true, AD, 0));
                        s.b14.push(self.a.tbz_fwd(true, AD, 8));
                    }
                }
                ColdKind::CopyExact(dst, src) => self.copy_exact_cold(dst, src),
                ColdKind::StStKept(n, pop, end) => {
                    self.ld_st(FA, TOP);
                    self.no_snan(FA, s);
                    self.phys(P, n);
                    self.st_st(FA, P);
                    self.set_tag(P, true);
                    if n & 7 != 0 {
                        self.exact_mask(P, 0, false);
                        self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
                        self.copy_exact_cold(P, TOP);
                    }
                    self.c1(false);
                    if pop {
                        self.pop();
                    }
                    let at = self.a.pos();
                    self.a.b(at, end);
                    continue;
                }
                ColdKind::KeptNan((regs, n)) => {
                    // a kept 80-bit value must be a normal finite one (exponent field 1..=0x7ffe,
                    // integer bit set): NaNs, infinities, denormals (DE in the interpreter's
                    // compare) and unsupported encodings (IE) take the slow path; a kept FILD
                    // m64 integer is a normal value
                    for &i in &regs[..n as usize] {
                        self.phys(AD, i);
                        self.a.lsrv(false, P, X17, AD);
                        let none = self.a.tbz_fwd(false, P, 0);
                        self.a.add_imm(true, P, ST, off::X87 + x87off::EXACT_SE);
                        self.a.ldr_reg(2, P, P, AD, true);
                        // (field + 1) & 0x7ffe is zero exactly for the fields 0 and 0x7fff
                        self.a.and_imm(false, P, P, 0x7fff);
                        self.a.add_imm(false, P, P, 1);
                        self.a.tst_imm(false, P, 0x7ffe);
                        s.b19.push(self.a.bcond_fwd(Cond::Eq));
                        self.a.add_imm(true, P, ST, off::X87 + x87off::EXACT_M);
                        self.a.ldr_reg(8, P, P, AD, true);
                        s.b14.push(self.a.tbz_fwd(false, P, 63));
                        let here = self.a.pos();
                        self.a.fix_tbz(none, here);
                    }
                }
                ColdKind::ClearExact(r) => self.exact_mask(r, 0, false),
                ColdKind::SwapExact(p, q) => self.swap_exact_cold(p, q),
                ColdKind::SignExact(neg) => {
                    // a kept 80-bit value: its sign word too; a kept integer: the slow path
                    self.a.lsrv(false, X17, X17, TOP);
                    s.b14.push(self.a.tbz_fwd(true, X17, 8));
                    let plain = self.a.tbz_fwd(false, X17, 0);
                    self.a.fix_tbz(plain, c.back);
                    // an unsupported encoding (unnormal, pseudo-NaN/infinity) has the
                    // indefinite as its double whatever its sign, so the double's FNEG/FABS
                    // below would no longer match the kept bits (reg80 then dropped them; FCHS
                    // of an FLD m80 unnormal, exec_fuzz): the interpreter
                    self.a.add_lsl(true, X17, ST, TOP, 3);
                    self.a.ldr_uoff(8, X17, X17, off::X87 + x87off::ST);
                    self.a.mov_imm(true, AD, crate::x87::INDEFINITE.to_bits());
                    self.a.cmp(true, X17, AD);
                    s.b19.push(self.a.bcond_fwd(Cond::Eq));
                    self.a.add_imm(true, AD, ST, off::X87 + x87off::EXACT_SE);
                    self.a.ldr_reg(2, X17, AD, TOP, true);
                    if neg {
                        self.a.eor_imm(false, X17, X17, 0x8000);
                    } else {
                        self.a.and_imm(false, X17, X17, 0x7fff);
                    }
                    self.a.str_reg(2, X17, AD, TOP, true);
                }
                ColdKind::Directed(dst, sum) => self.directed_cold(dst, sum, s),
                ColdKind::F32Directed => self.f32_directed(s),
                ColdKind::St64Ue => {
                    assert!(self.a.tst_imm(true, P, 0x7ff0_0000_0000_0000));
                    let at = self.a.pos();
                    self.a.bcond(Cond::Ne, at, c.back);
                    assert!(self.a.tst_imm(true, P, 0x7fff_ffff_ffff_ffff));
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, c.back);
                    s.b19.push(self.a.bcond_fwd(Cond::Al));
                    // (ends with its own branches)
                    continue;
                }
                ColdKind::F32Wide(cvt) => {
                    // +-0.0 stores exactly with no host flag: jump back to the fast convert
                    // without MRS/MSR FPSR. Everything else runs the convert with FPSR saved
                    // and restored except for the convert's IXC (bit 4, 0x10): drops host
                    // UFC/OFC (no MXCSR.UE/OE; IOC cannot occur because sNaN took StNan
                    // first) while leaving PE as the fast path does. P is free until the
                    // final fmov; AD may hold the store address.
                    self.a.lsl_imm(true, X17, P, 1);
                    let zero = self.a.cbz_fwd(true, false, X17);
                    self.a.fix_bcond(zero, cvt);
                    self.a.mrs_fpsr(X17);
                    self.a.fcvt_sd(FB, FA);
                    self.a.fcvt_ds(FE, FB);
                    self.a.mrs_fpsr(P);
                    assert!(self.a.and_imm(true, P, P, 0x10));
                    self.a.orr(true, X17, X17, P);
                    self.a.msr_fpsr(X17);
                    self.a.fmov_from_fp(false, P, FB);
                }
                ColdKind::F32Edge => {
                    // the float's exponent field: 0 (a zero or denormal: UE) or 0xff (OE)
                    self.a.ubfx(false, X17, P, 23, 8);
                    let huge = self.a.cbz_fwd(false, true, X17);
                    s.b14.push(self.a.tbz_fwd(false, CS, 4));
                    self.a.orr_imm(false, CS, CS, SW_PE | SW_UE);
                    let at = self.a.pos();
                    self.a.b(at, c.back);
                    let here = self.a.pos();
                    self.a.fix_bcond(huge, here);
                    s.b14.push(self.a.tbz_fwd(false, CS, 3));
                    self.a.orr_imm(false, CS, CS, SW_PE);
                    self.a.orr_imm(false, CS, CS, SW_OE);
                }
                ColdKind::FistKept(plain) => {
                    self.a.lsrv(false, X17, X17, TOP);
                    let no_ext = self.a.tbz_fwd(false, X17, 0);
                    let d = self.fistp_ext80(s);
                    self.a.fix_bcond(d, c.back);
                    let here = self.a.pos();
                    self.a.fix_tbz(no_ext, here);
                    let no_int = self.a.tbz_fwd(false, X17, 8);
                    self.a.fix_tbz(no_int, plain);
                    // the exact FILD m64 value while the register still holds its rounding
                    self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
                    self.a.ldr_reg(8, P, X17, TOP, true);
                    self.a.scvtf(true, true, FE, P);
                    self.a.fcmp_s(true, FE, FA);
                    s.b19.push(self.a.bcond_fwd(Cond::Ne));
                    self.c1(false);
                }
                ColdKind::Pc64(kind, dst, x, y) => self.pc64_cold(kind, dst, x, y, s),
                ColdKind::TrigEdge(op) => {
                    // below the range (the 32-bit difference negative): x, 1, x; PE unless a
                    // zero (unmasked: the slow path); above: the slow path
                    s.b14.push(self.a.tbz_fwd(false, X17, 31));
                    self.a.fmov_d(FR, FA);
                    if op == 1 {
                        self.a.fmov_d_imm(FR, 0x70);
                    }
                    self.a.fmov_d_imm(FE, 0x70);
                    self.a.fmov_from_fp(true, X17, FA);
                    self.a.lsl_imm(true, X17, X17, 1);
                    let zero = self.a.cbz_fwd(true, false, X17);
                    self.a.fix_bcond(zero, c.back);
                    s.b14.push(self.a.tbz_fwd(false, CS, 5));
                    self.a.orr_imm(false, CS, CS, SW_PE);
                }
                ColdKind::FildBig => {
                    // AD = the integer (FE), P the new top: kept unless the double holds it.
                    // |double| = 2^63 (inexact unless i64::MIN, which the double holds) would
                    // make FCVTZS raise the host's IOC (MXCSR.IE): tested on the exponent first.
                    self.a.fmov_from_fp(true, AD, FE);
                    self.a.mov_imm(true, X17, 1 << 63);
                    self.a.cmp(true, AD, X17);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, c.back);
                    self.a.fmov_from_fp(true, X17, FA);
                    self.a.ubfx(true, X17, X17, 52, 11);
                    self.a.cmp_imm(false, X17, 1023 + 63);
                    let big = self.a.bcond_fwd(Cond::Eq);
                    self.a.fcvt_i64(true, true, X17, FA);
                    self.a.cmp(true, X17, AD);
                    let at = self.a.pos();
                    self.a.bcond(Cond::Eq, at, c.back);
                    let here = self.a.pos();
                    self.a.fix_bcond(big, here);
                    self.a.add_imm(true, X17, ST, off::X87 + x87off::EXACT_M);
                    self.a.str_reg(8, AD, X17, P, true);
                    self.exact_mask(P, 0x100, true);
                }
            }
            let at = self.a.pos();
            self.a.b(at, c.back);
        }
    }
}
