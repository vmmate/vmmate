//! STATEMAP (TIER3 stage 1, WP-A; `Config::statemap`, `VMMATE_X86_STATEMAP=1`): a state record
//! per guest instruction beside the bounds table, for state that is not in its tier-1 home at
//! the instruction's start.
//!
//! Tier 1's contract has been that every guest register is in its pinned host register or in
//! `CpuState` at every instruction that can raise: the lazy flags record in x13/x14/x6/x7, the
//! YMM upper halves in `CpuState::ymmh`. A record relaxes that for one instruction: the flags
//! may be in NZCV (plus a result and an AF word in host registers) or pending (the producer's
//! kind known, its operands in host registers), and a YMM upper half may live only in a pool
//! register (v18..v31). No record means canonical (the old contract).
//!
//! - **Recording:** the translator records where it pushes the instruction's bounds entry
//!   (`Tr::one`, `Tr::insn_state` in translate.rs); out-of-line tails inherit the record of the
//!   instruction they belong to. Code that makes the state canonical again inside an
//!   instruction (before a helper call, an exit, an ARM64EC or native call) pushes a second
//!   bounds entry without a record (`Tr::state_point`, `Tr::state_canon`).
//! - **Applying:** every path that turns a host signal into guest state finds the record with
//!   [`super::Jit::insn_at`] and applies it from the signal context after the spill
//!   ([`apply_state`]): guest faults and float traps (fault.rs `redirect_exit`), self-writes
//!   (`smc_fault`), accesses moved into the patch arena by the alignment back-patch (the arena
//!   stub maps back to its origin, [`super::Jit::patch_origin`]), and dropped or retired blocks
//!   (their records stay beside their bounds in `dead`).
//! - **Construction rule (§3.2 of the TIER3 plan):** within one guest instruction no host word
//!   that can raise may follow a host word that destroys state the instruction's record names,
//!   and no helper call, exit or call out may run under a non-canonical record. [`check`] proves
//!   it for every translation that has records before it is published; a translation that
//!   fails is translated again without records (a gap costs speed, not precision), and debug
//!   builds panic so that the corpora find it.
//!
//! Prior art: IA-32 EL's recovery records (published) rebuild
//! exact state at a fault from tables instead of storing it before every access; our tier 2
//! uses cold stubs per access instead (fault.rs `t2_deopt_at`): a record needs no code per
//! access, one table lookup per fault.

use super::host::{self, Mc};
use crate::flags;
use crate::state::{CpuState, fl};
use std::sync::atomic::{AtomicU64, Ordering};

/// Where a value of a record lives at the instruction's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "FLAGS2 (WP-B) makes Gp and Imm locations")]
pub(crate) enum Loc {
    None,
    /// A guest register's pinned host register (x0..x30 numbering).
    Gp(u8),
    /// A host register the translator does not reuse until the next record.
    Reserved(u8),
    Imm(u64),
}

/// How to make the guest flags exact at the instruction's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "FLAGS2 (WP-B) makes Nzcv records")]
pub(crate) enum FlagsAt {
    /// The lazy record in x13/x14/x6/x7 (tier 1's contract).
    Stored,
    /// CF/ZF/SF/OF in NZCV as the producer `kind` (`crate::flags` ADD..SBB) of `size` bytes
    /// left them: C is x86's CF for ADD and ADC, its complement for SUB and SBB (Arm's
    /// borrow); LOGIC has CF = OF = 0; INC and DEC keep CF from the stored record (their
    /// lazy record was not stored). PF from `res`, AF from `aux` (src1 ^ src2; Loc::None:
    /// AF is dead and taken as 0). `res` holds the guest-width result in its low bits (not a
    /// top-aligned compare operand): PF reads its low byte, AF bit 4 of `aux`.
    Nzcv {
        kind: u8,
        size: u8,
        res: Loc,
        aux: Loc,
    },
    /// The producer is known, its operands where the locations say; NZCV is not used.
    Pending {
        kind: u8,
        size: u8,
        res: Loc,
        src1: Loc,
        src2: Loc,
    },
    /// `Config::lazy_fault_flags`: signed `IMUL` (`imul r, r/m` or `imul r, r/m, imm`) of
    /// `size` bytes (4 or 8) whose flags were not materialized. At fault time, `apply_flags`
    /// recomputes `FlagState::set_imul(size, val(src1), val(src2))` (the exact same helper
    /// `crate::interp` calls): `CF = OF = signed_overflow`, `SF/ZF/PF` from low `size` bytes,
    /// `AF = 0`, non-arithmetic RFLAGS bits preserved.
    Imul { size: u8, src1: Loc, src2: Loc },
    /// `Config::lazy_fault_flags`: `TEST r/m, imm` whose result `FRES = (src >> shift) & imm`
    /// was skipped on the hot path (e.g. fused `TBZ`/`TBNZ`). At fault time, `apply_flags`
    /// sets `LOGIC` of `(val(src) >> shift) & imm` at `size` (`CF = OF = AF = 0`, `ZF/SF/PF`
    /// from the masked value). `shift` is 0, or 8 when `size == 1` (`High8`).
    TestImm {
        size: u8,
        shift: u8,
        src: Loc,
        imm: u64,
    },
}

/// State at the start of one guest instruction that is not in its tier-1 home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InsnState {
    pub flags: FlagsAt,
    /// Bit k: YMM k's upper half is only in a pool register.
    pub ymm_dirty: u16,
    /// The pool register (18..31) holding upper half k while bit k of `ymm_dirty` is set, or
    /// [`YMM_ZERO`]: the upper half is zero and was not stored.
    pub ymm_reg: [u8; 16],
    /// Bit n: MMn's value is only in a pool register (OPT-X64 MMXR, `Config::mmxr`), the one
    /// `mm_reg[n]` names (18..31).
    pub mm_dirty: u8,
    pub mm_reg: [u8; 8],
    /// Bit n: MMn's sign/exponent mark (0xffff after its write in this run) is not stored yet.
    pub se_owed: u8,
}

/// [`InsnState::ymm_reg`]: the upper half is zero (a VEX.128 write) and was not stored.
pub(crate) const YMM_ZERO: u8 = 0xff;

impl InsnState {
    /// The canonical state (what no record means).
    pub(crate) const CANONICAL: InsnState = InsnState {
        flags: FlagsAt::Stored,
        ymm_dirty: 0,
        ymm_reg: [0; 16],
        mm_dirty: 0,
        mm_reg: [0; 8],
        se_owed: 0,
    };

    pub(crate) fn is_canonical(&self) -> bool {
        self.flags == FlagsAt::Stored
            && self.ymm_dirty == 0
            && self.mm_dirty == 0
            && self.se_owed == 0
    }

    /// The host state the record names: (NZCV, general registers, vector registers) as masks.
    pub(crate) fn named(&self) -> (bool, u32, u32) {
        let reg = |l: Loc| match l {
            Loc::Gp(r) | Loc::Reserved(r) if r < 31 => 1u32 << r,
            _ => 0,
        };
        let (nzcv, x) = match self.flags {
            FlagsAt::Stored => (false, 0),
            FlagsAt::Nzcv { res, aux, .. } => (true, reg(res) | reg(aux)),
            FlagsAt::Pending {
                res, src1, src2, ..
            } => (false, reg(res) | reg(src1) | reg(src2)),
            FlagsAt::Imul { src1, src2, .. } => (false, reg(src1) | reg(src2)),
            FlagsAt::TestImm { src, .. } => (false, reg(src)),
        };
        let mut v = 0u32;
        for k in 0..16 {
            if self.ymm_dirty & (1 << k) != 0 && self.ymm_reg[k] < 32 {
                v |= 1 << self.ymm_reg[k];
            }
        }
        for n in 0..8 {
            if self.mm_dirty & (1 << n) != 0 && self.mm_reg[n] < 32 {
                v |= 1 << self.mm_reg[n];
            }
        }
        (nzcv, x, v)
    }

    /// Can [`apply_state`] apply it? (Kinds it knows, operand sizes, registers that exist.)
    pub(crate) fn well_formed(&self) -> bool {
        let loc = |l: Loc| match l {
            Loc::Gp(r) | Loc::Reserved(r) => r < 31,
            Loc::None | Loc::Imm(_) => true,
        };
        let size = |s: u8| matches!(s, 1 | 2 | 4 | 8);
        let flags = match self.flags {
            FlagsAt::Stored => true,
            FlagsAt::Nzcv {
                kind,
                size: s,
                res,
                aux,
            } => {
                matches!(
                    kind as u64,
                    flags::ADD
                        | flags::SUB
                        | flags::ADC
                        | flags::SBB
                        | flags::LOGIC
                        | flags::INC
                        | flags::DEC
                        | flags::NZCV
                ) && size(s)
                    && res != Loc::None
                    && loc(res)
                    && loc(aux)
            }
            FlagsAt::Pending {
                kind,
                size: s,
                res,
                src1,
                src2,
            } => {
                let k = kind as u64;
                let shift_ok = !matches!(k, flags::SHL | flags::SHR | flags::SAR)
                    || (res != Loc::None
                        && src1 != Loc::None
                        && match src2 {
                            Loc::Imm(c) => c >= 1 && c <= if s == 8 { 63 } else { 31 },
                            Loc::Reserved(_) | Loc::Gp(_) => true,
                            Loc::None => false,
                        });
                (flags::ADD..=flags::SBB).contains(&k)
                    && size(s)
                    && loc(res)
                    && loc(src1)
                    && loc(src2)
                    && shift_ok
            }
            FlagsAt::Imul {
                size: s,
                src1,
                src2,
            } => {
                matches!(s, 4 | 8)
                    && src1 != Loc::None
                    && src2 != Loc::None
                    && loc(src1)
                    && loc(src2)
            }
            FlagsAt::TestImm {
                size: s,
                shift,
                src,
                ..
            } => size(s) && (shift == 0 || (shift == 8 && s == 1)) && src != Loc::None && loc(src),
        };
        flags
            && (0..16).all(|k| {
                self.ymm_dirty & (1 << k) == 0
                    || (18..32).contains(&self.ymm_reg[k])
                    || self.ymm_reg[k] == YMM_ZERO
            })
            && (0..8).all(|n| self.mm_dirty & (1 << n) == 0 || (18..32).contains(&self.mm_reg[n]))
    }
}

/// The record of bounds entry `i` in a translation's sparse records (sorted by bounds index).
pub(crate) fn record(states: &[(u32, InsnState)], i: usize) -> Option<&InsnState> {
    let i = u32::try_from(i).ok()?;
    states
        .binary_search_by_key(&i, |s| s.0)
        .ok()
        .map(|k| &states[k].1)
}

/// The bounds entry of host byte offset `off`: the last pushed at or before it (bounds of
/// regions and tails are not ascending; the fault mapping has always taken the last one).
pub(crate) fn bound_index(bounds: &[(u32, u64)], off: u32) -> Option<usize> {
    bounds.iter().rposition(|&(h, _)| h <= off)
}

/// Which raising path applied a record (`statemap_applied{path}` in VMMATE_X86_STATS).
pub(crate) mod path {
    pub const FAULT: usize = 0;
    pub const FP: usize = 1;
    pub const ROLLBACK: usize = 2;
    pub const SMC: usize = 3;
    pub const ALIGN: usize = 4;
}

/// Records applied, per [`path`]: a guest fault, a float trap, a write to the running code, a
/// fault at an access the alignment back-patch moved; ROLLBACK counts NaN rollbacks out of an
/// instruction with a record, which apply nothing (the second pass faults at its own instruction
/// and applies that one's record, counted as FAULT).
pub static STATEMAP_APPLIED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Blocks compared by the check mode ([`check_mode_on`]).
pub static STATEMAP_CHECKED: AtomicU64 = AtomicU64::new(0);
static CHECK_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VMMATE_X86_STATEMAP_CHECK=1` (tests): every block is also translated with
/// [`super::Config::statemap`] off and on, and with fault_flags on, off and on with the test hook
/// (records at every producer, the construction rule checked); each pair must be the same code
/// word for word (stage 1 makes records, never code). A difference panics.
pub fn check_mode_on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match CHECK_MODE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => *ENV.get_or_init(|| {
            std::env::var_os("VMMATE_X86_STATEMAP_CHECK").is_some_and(|v| v == "1")
        }),
    }
}

/// Tests: the check mode on or off (None: the environment's).
pub fn set_check_mode(on: Option<bool>) {
    CHECK_MODE.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Count one applied record of `path` (signal-safe: a relaxed add).
pub(crate) fn note_applied(path: usize) {
    if let Some(c) = STATEMAP_APPLIED.get(path) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// Make `c` exact at the instruction `st` belongs to, from the signal context `mc` (after
/// fault.rs `spill_context` copied the pinned registers, the lazy record and v0..v15). Reads
/// pstate's NZCV, general registers and v18..v31; allocates nothing and takes no lock.
///
/// # Safety
/// `mc` is the live signal context of the thread whose state `c` is, interrupted in generated
/// code at an instruction whose record `st` is.
pub(crate) unsafe fn apply_state(c: &mut CpuState, mc: Mc, st: &InsnState) {
    // SAFETY: this function's contract.
    let (ss, ns) = unsafe { (&*host::ss(mc), &*host::ns(mc)) };
    let reg = |r: u8| -> u64 {
        match r {
            0..=28 => ss.__x[r as usize],
            29 => ss.__fp,
            30 => ss.__lr,
            _ => 0,
        }
    };
    let val = |l: Loc| -> u64 {
        match l {
            Loc::None => 0,
            Loc::Gp(r) | Loc::Reserved(r) => reg(r),
            Loc::Imm(v) => v,
        }
    };
    apply_flags(c, ss.__cpsr, &val, st.flags);
    for k in 0..16 {
        if st.ymm_dirty & (1 << k) == 0 {
            continue;
        }
        c.ymmh[k] = match st.ymm_reg[k] {
            YMM_ZERO => [0, 0],
            r @ 18..=31 => {
                let v = ns.__v[r as usize];
                [v as u64, (v >> 64) as u64]
            }
            _ => continue,
        };
    }
    // (OPT-X64 MMXR: MMn's value from the low half of its pool register, its owed
    // sign/exponent mark; the tags and st_stale mark were stored by the run's prologue)
    for n in 0..8 {
        if st.mm_dirty & (1 << n) != 0 && (18..32).contains(&st.mm_reg[n]) {
            c.x87.exact_m[n] = ns.__v[st.mm_reg[n] as usize] as u64;
        }
        if st.se_owed & (1 << n) != 0 {
            c.x87.exact_se[n] = 0xffff;
        }
    }
}

/// The flags half of [`apply_state`]: `cpsr` is the context's pstate, `val` reads a location.
fn apply_flags(c: &mut CpuState, cpsr: u32, val: &dyn Fn(Loc) -> u64, f: FlagsAt) {
    match f {
        FlagsAt::Stored => {}
        FlagsAt::Nzcv { kind, res, aux, .. } => {
            let kind = kind as u64;
            let (n, z, cy, v) = (
                cpsr & (1 << 31) != 0,
                cpsr & (1 << 30) != 0,
                cpsr & (1 << 29) != 0,
                cpsr & (1 << 28) != 0,
            );
            let cf = match kind {
                flags::ADD | flags::ADC => cy,
                flags::SUB | flags::SBB | flags::NZCV => !cy,
                flags::INC | flags::DEC => c.flags.cf(),
                _ => false,
            };
            let of = kind != flags::LOGIC && v;
            let r = val(res);
            let af = kind != flags::LOGIC && aux != Loc::None && (val(aux) ^ r) & 0x10 != 0;
            let pf = (r as u8).count_ones().is_multiple_of(2);
            let bits = (cf as u64 * fl::CF)
                | (pf as u64 * fl::PF)
                | (af as u64 * fl::AF)
                | (z as u64 * fl::ZF)
                | (n as u64 * fl::SF)
                | (of as u64 * fl::OF);
            let keep = c.flags.rflags & !(fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF);
            c.flags.set_rflags(keep | bits);
        }
        FlagsAt::Pending {
            kind,
            size,
            res,
            src1,
            src2,
        } => {
            let kind = kind as u64;
            // (CF survives INC/DEC: tier 1 saved it in RFLAGS before the instruction, as
            // FlagState::set_incdec does; the stored record may be older than the one that
            // CF came from, Config::rmw_pend's pending INC after a pending producer)
            c.flags
                .set(kind, size as u64, val(res), val(src1), val(src2));
        }
        FlagsAt::Imul { size, src1, src2 } => {
            c.flags.set_imul(size as u64, val(src1), val(src2));
        }
        FlagsAt::TestImm {
            size,
            shift,
            src,
            imm,
        } => {
            let r = (val(src) >> shift) & imm;
            c.flags.set(flags::LOGIC, size as u64, r, 0, 0);
        }
    }
}

/// What one host word does, for [`check`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fx {
    /// It can raise a signal that maps to guest state: an access through a register other
    /// than CpuState's, the data area's, the ring's or sp, or a float operation.
    pub raises: bool,
    /// A call (BL, BLR): a helper or a call out; everything is clobbered.
    pub call: bool,
    /// An indirect exit (BR, RET).
    pub exit: bool,
    pub nzcv: bool,
    /// General registers it writes (bit n: xn; x31 is never set).
    pub x: u32,
    /// Vector registers it writes.
    pub v: u32,
}

/// The [`Fx`] of AArch64 word `w`. Conservative where the decode is coarse: every Advanced
/// SIMD or float data-processing word but moves, permutes and immediates is taken to raise
/// (FPCR.IDE under an FTZ-alone MXCSR traps any float operation), every load or store through
/// a guest address may raise, and an encoding not listed writes every register and NZCV.
pub(crate) fn effects(w: u32) -> Fx {
    const ST: u32 = super::ST;
    const TBL: u32 = super::TBL;
    const RING: u32 = super::RING;
    let rd = w & 31;
    let rn = (w >> 5) & 31;
    let xbit = |r: u32| if r < 31 { 1u32 << r } else { 0 };
    let all = Fx {
        raises: false,
        call: false,
        exit: false,
        nzcv: true,
        x: u32::MAX >> 1,
        v: u32::MAX,
    };
    let mut fx = Fx::default();
    match (w >> 25) & 0xf {
        // data processing, immediate
        0b1000 | 0b1001 => {
            match (w >> 23) & 7 {
                0b010 => fx.nzcv = w & (1 << 29) != 0,
                0b100 => fx.nzcv = (w >> 29) & 3 == 3,
                _ => {}
            }
            fx.x = xbit(rd);
        }
        // branches, exception generation, system
        0b1010 | 0b1011 => {
            if w & 0xfc00_0000 == 0x9400_0000 {
                fx = Fx {
                    raises: true,
                    call: true,
                    ..all
                };
            } else if w & 0xfe00_0000 == 0xd600_0000 {
                match (w >> 21) & 0xf {
                    0b0001 | 0b1001 => {
                        fx = Fx {
                            raises: true,
                            call: true,
                            ..all
                        };
                    }
                    _ => fx.exit = true,
                }
            } else if w & 0xff00_0000 == 0xd400_0000 {
                // SVC, HVC, SMC, BRK, HLT
                fx = Fx {
                    raises: true,
                    ..all
                };
            } else if w & 0xffc0_0000 == 0xd500_0000 {
                if w & 0xffff_ffe0 == 0xd51b_4200 || w & 0xfff8_f01f == 0xd500_401f {
                    // MSR NZCV, xt; the PSTATE immediates (CFINV, XAFLAG, AXFLAG, ...)
                    fx.nzcv = true;
                } else if w & 0xfff0_0000 == 0xd530_0000 || w & 0xfff8_0000 == 0xd528_0000 {
                    // MRS, SYSL
                    fx.x = xbit(rd);
                }
            }
        }
        // loads and stores
        0b0100 | 0b0110 | 0b1100 | 0b1110 => {
            let vbit = w & (1 << 26) != 0;
            let guest = !matches!(rn, ST | TBL | RING | 31);
            let rt2 = (w >> 10) & 31;
            let tgt = |fx: &mut Fx, r: u32| {
                if vbit {
                    fx.v |= 1 << r;
                } else {
                    fx.x |= xbit(r);
                }
            };
            if w & 0x3b00_0000 == 0x1800_0000 {
                // load register (literal): the block's own words
                if vbit || (w >> 30) != 3 {
                    tgt(&mut fx, rd);
                }
            } else if w & 0x3f00_0000 == 0x0800_0000 {
                // exclusives, ordered, compare and swap: their status or old value too
                fx.raises = guest;
                fx.x = xbit(rd) | xbit(rt2) | xbit((w >> 16) & 31);
                if w & (1 << 21) != 0 && w & (1 << 23) != 0 {
                    // CASP: the register pair Rs, Rs+1
                    fx.x |= xbit(((w >> 16) & 31) + 1);
                }
            } else if w & 0x3f20_0c00 == 0x1900_0000 {
                // LDAPUR/STLUR
                fx.raises = guest;
                if (w >> 22) & 3 != 0 {
                    fx.x = xbit(rd);
                }
            } else if w & 0x3800_0000 == 0x2800_0000 {
                // pairs
                fx.raises = guest;
                if w & (1 << 22) != 0 {
                    tgt(&mut fx, rd);
                    tgt(&mut fx, rt2);
                }
                if (w >> 23) & 1 == 1 {
                    fx.x |= xbit(rn);
                }
            } else if w & 0x3800_0000 == 0x3800_0000 {
                fx.raises = guest;
                let (size, opc) = (w >> 30, (w >> 22) & 3);
                let load = if vbit {
                    opc & 1 == 1
                } else {
                    opc != 0 && !(size == 3 && opc == 2)
                };
                let regform = w & (1 << 24) == 0 && w & (1 << 21) != 0;
                let atomic = regform && (w >> 10) & 3 == 0;
                if load || atomic {
                    tgt(&mut fx, rd);
                }
                if w & (1 << 24) == 0 && w & (1 << 21) == 0 && (w >> 10) & 1 == 1 {
                    // pre- or post-index
                    fx.x |= xbit(rn);
                }
                if regform && (w >> 10) & 1 == 1 {
                    // LDRAA/LDRAB (their writeback)
                    fx.x |= xbit(rd) | xbit(rn);
                }
            } else if w & 0xbe00_0000 == 0x0c00_0000 {
                // vector structures: up to four registers, writeback
                fx.raises = guest;
                if w & (1 << 22) != 0 {
                    for k in 0..4 {
                        fx.v |= 1 << ((rd + k) & 31);
                    }
                }
                if w & (1 << 23) != 0 {
                    fx.x |= xbit(rn);
                }
            } else {
                fx = Fx {
                    raises: guest,
                    ..all
                };
            }
        }
        // data processing, register
        0b0101 | 0b1101 => {
            let op = (w >> 21) & 0xff;
            if (w >> 24) & 0x1f == 0b01010 {
                fx.nzcv = (w >> 29) & 3 == 3;
                fx.x = xbit(rd);
            } else if (w >> 24) & 0x1f == 0b01011 {
                fx.nzcv = w & (1 << 29) != 0;
                fx.x = xbit(rd);
            } else if op == 0b1101_0000 {
                if (w >> 10) & 0x3f == 0 {
                    fx.nzcv = w & (1 << 29) != 0;
                    fx.x = xbit(rd);
                } else {
                    // RMIF, SETF8/16
                    fx.nzcv = true;
                }
            } else if op == 0b1101_0010 {
                // CCMP, CCMN
                fx.nzcv = true;
            } else {
                // conditional select, 1/2/3-source
                fx.x = xbit(rd);
            }
        }
        // Advanced SIMD and floating point data processing
        0b0111 | 0b1111 => {
            if w & 0xff20_3c07 == 0x1e20_2000 || w & 0xff20_0c00 == 0x1e20_0400 {
                // FCMP/FCMPE, FCCMP/FCCMPE
                fx.raises = true;
                fx.nzcv = true;
            } else if w & 0x7f20_fc00 == 0x1e20_0000 {
                // float <-> integer
                let (rmode, opcode) = ((w >> 19) & 3, (w >> 16) & 7);
                match opcode {
                    0 | 1 | 4 | 5 => {
                        fx.raises = true;
                        fx.x = xbit(rd);
                    }
                    6 => {
                        fx.x = xbit(rd);
                        if rmode == 3 {
                            // FJCVTZS sets Z
                            fx.raises = true;
                            fx.nzcv = true;
                        }
                    }
                    7 => fx.v = 1 << rd,
                    _ => {
                        fx.raises = true;
                        fx.v = 1 << rd;
                    }
                }
            } else if w & 0x7f20_0000 == 0x1e00_0000 {
                // float <-> fixed point
                fx.raises = true;
                if (w >> 17) & 3 == 0 {
                    fx.x = xbit(rd);
                } else {
                    fx.v = 1 << rd;
                }
            } else if w & 0x9fe0_8400 == 0x0e00_0400 {
                // DUP/INS/UMOV/SMOV
                if (w >> 29) & 1 == 0 && matches!((w >> 11) & 0xf, 0b0101 | 0b0111) {
                    fx.x = xbit(rd);
                } else {
                    fx.v = 1 << rd;
                }
            } else if w & 0x9ff8_0400 == 0x0f00_0400
                || w & 0xff20_1fe0 == 0x1e20_1000
                || w & 0xbf20_8c00 == 0x0e00_0000
                || w & 0xbf20_8c00 == 0x0e00_0800
                || w & 0xbfe0_8400 == 0x2e00_0000
                || w & 0xff3f_fc00 == 0x1e20_4000
            {
                // MOVI/MVNI/FMOV (vector immediate), FMOV (scalar immediate), TBL/TBX,
                // ZIP/UZP/TRN, EXT, FMOV (register)
                fx.v = 1 << rd;
            } else {
                fx.raises = simd_fp(w);
                fx.v = 1 << rd;
            }
        }
        // UDF, SVE and the unallocated groups: anything
        _ => {
            fx = Fx {
                raises: true,
                ..all
            }
        }
    }
    fx
}

/// Whether a word of the SIMD and floating-point data-processing group can raise: only
/// floating-point operations do (a float exception under FPCR's trap enables, jit::fpcr_stub).
/// Integer Advanced SIMD (add, sub, logic, shifts, integer compares, abs, min/max, mul, the
/// widening and narrowing forms, saturating arithmetic, permutes, AES, PMULL) never raises.
/// Unknown encodings count as raising.
fn simd_fp(w: u32) -> bool {
    let vector = w & 0x9e00_0000 == 0x0e00_0000;
    let scalar = w & 0xde00_0000 == 0x5e00_0000;
    if !vector && !scalar {
        // scalar floating point, float <-> integer, FMADD and the rest
        return true;
    }
    if w & 0xff3e_0c00 == 0x4e28_0800 {
        // AESE/AESD/AESMC/AESIMC
        return false;
    }
    let bit = |k: u32| (w >> k) & 1 == 1;
    if bit(24) {
        if bit(10) {
            // shift by immediate (immh != 0): only SCVTF/UCVTF and FCVTZS/FCVTZU (fixed point)
            let opcode = (w >> 11) & 0x1f;
            return (w >> 19) & 0xf == 0 || matches!(opcode, 0b11100 | 0b11111);
        }
        // by element: FMLA, FMLS, FMUL, FMULX (and SQRDMULH, counted with them); FMLAL,
        // FMLSL, FMLAL2, FMLSL2
        let (opcode, u) = ((w >> 12) & 0xf, bit(29));
        return opcode & 3 == 1 || matches!((opcode, u), (0 | 4, false) | (8 | 12, true));
    }
    if !bit(21) {
        // FP16 three same, three same extra (FCMLA, FCADD, the dot products)
        return true;
    }
    match (w >> 10) & 3 {
        // three different (widening, narrowing, PMULL)
        0b00 => false,
        // three same: the floating-point opcodes are 11xxx
        0b01 | 0b11 => (w >> 11) & 0x1f >= 0b11000,
        _ => {
            let opcode = (w >> 12) & 0x1f;
            match (w >> 17) & 0xf {
                // two-register miscellaneous: the integer opcodes (REV, xADDLP, CLS/CLZ, CNT,
                // NOT, RBIT, xQABS, CMxx #0, ABS/NEG, XTN, SQXTN, SHLL, UQXTN)
                0b0000 => !(opcode < 12 || (18..=21).contains(&opcode)),
                // across lanes and scalar pairwise: FMAXNMV, FMAXV, FMINNMV, FMINV; FADDP,
                // FMAXNMP, FMAXP, FMINNMP, FMINP
                0b1000 => matches!(opcode, 0b01100 | 0b01101 | 0b01111),
                _ => true,
            }
        }
    }
}

/// The construction rule over one translation (`code` as emitted at offset 0; `exits`: byte
/// offsets of its link slots and of its branches to stubs; `fpcr`: byte offsets of its BLs to
/// the FPCR stub, which return having clobbered x16, x17, x30 and NZCV). Main-line code (before `fin`, where
/// `Tr::finish` began) is checked word by word against the record of its bounds entry;
/// out-of-line code after `fin` only from a bounds entry pushed there (a tail, a state point) to
/// the next unconditional branch or exit. A tail starts from what its instruction's main-line
/// code under a record destroyed (it is entered from that code; after a state point the
/// instruction is canonical and its tails have no record), not from other tails. `explain`
/// builds [`CheckErr::msg`] (empty without it: a release translation reads only `eager`).
/// A broken construction rule: `eager` names the guest instruction when making it canonical at
/// its start mends it (a branch went past the state point a slow path pushed: Tr::sm_eager).
#[derive(Debug)]
pub(crate) struct CheckErr {
    pub eager: Option<u64>,
    pub msg: String,
}

impl std::fmt::Display for CheckErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub(crate) fn check(
    code: &[u32],
    bounds: &[(u32, u64)],
    states: &[(u32, InsnState)],
    exits: &[u32],
    fpcr: &[u32],
    fin: u32,
    explain: bool,
) -> Result<(), CheckErr> {
    if states.is_empty() {
        return Ok(());
    }
    for &(i, st) in states {
        if !st.well_formed() || bounds.get(i as usize).is_none() {
            return Err(CheckErr {
                eager: None,
                msg: if explain {
                    format!("record of bounds entry {i} cannot be applied: {st:?}")
                } else {
                    String::new()
                },
            });
        }
    }
    let ascending = bounds.windows(2).all(|p| p[0].0 <= p[1].0);
    // the signed byte displacement of a direct branch word
    let rel = |w: u32| -> Option<i64> {
        let (imm, bits) = if w & 0xfc00_0000 == 0x1400_0000 {
            (w & 0x3ff_ffff, 26)
        } else if w & 0xff00_0010 == 0x5400_0000 || w & 0x7e00_0000 == 0x3400_0000 {
            ((w >> 5) & 0x7_ffff, 19)
        } else if w & 0x7e00_0000 == 0x3600_0000 {
            ((w >> 5) & 0x3fff, 14)
        } else {
            return None;
        };
        Some(i64::from((imm << (32 - bits)) as i32 >> (32 - bits)) * 4)
    };
    let fwd = |w: u32, off: u32| -> Option<u32> {
        rel(w)
            .filter(|&d| d > 0)
            .map(|d| off.wrapping_add(d as u32))
    };
    // what each tail with a record destroyed, and where its B returns into the main line
    let mut back: Vec<(u32, u64, (bool, u32, u32))> = Vec::new();
    for (i, &(h, rip)) in bounds.iter().enumerate() {
        if h < fin || record(states, i).is_none() {
            continue;
        }
        let mut k = (false, 0u32, 0u32);
        for (j, &w) in code.iter().enumerate().skip(h as usize / 4) {
            let off = (4 * j) as u32;
            let fx = effects(w);
            if w & 0xfc00_0000 == 0x1400_0000 {
                let d = ((w & 0x3ff_ffff) << 6) as i32 >> 4;
                let t = off.wrapping_add(d as u32);
                if t < fin {
                    back.push((t, rip, k));
                }
                break;
            }
            if exits.contains(&off) || fx.exit {
                break;
            }
            k = (k.0 | fx.nzcv, k.1 | fx.x, k.2 | fx.v);
        }
    }
    let falls_through = |j: usize| -> bool {
        let pw = code[j];
        let poff = (4 * j) as u32;
        pw & 0xfc00_0000 != 0x1400_0000
            && pw & 0xff00_001e != 0x5400_000e
            && !effects(pw).exit
            && !exits.contains(&poff)
    };
    let main_words = (fin as usize / 4).min(code.len());
    let branched_from_outside = |from: usize, to: usize, target: u32| -> bool {
        code[..main_words].iter().enumerate().any(|(j, &bw)| {
            !(from..to).contains(&j)
                && rel(bw).is_some_and(|d| ((4 * j) as u32).wrapping_add(d as u32) == target)
        })
    };
    let mut cursor = 0usize;
    let mut cur: Option<usize> = None;
    let mut open = false;
    let mut killed = (false, 0u32, 0u32);
    // Straight-line tracker for `ADD X17, ST, #mm_off(0)` followed directly by `STP/LDP D [X17]`
    // within `EXACT_M` (`0..=48`, covering `MM0..MM7` pairs) with no intervening branch target
    // (Config::vra paired MMX mflush/pool_reload: [X17, #off] is CpuState, never faults).
    const MM0_OFF: u32 = crate::state::off::X87 + crate::x87::x87off::EXACT_M;
    const _: () = assert!(MM0_OFF < 4096);
    const ADD_X17_ST_MM0: u32 = 0x9100_0391 | ((MM0_OFF & 0xfff) << 10);
    let mut branch_targets = vec![false; code.len()];
    for (k, &w) in code.iter().enumerate() {
        if let Some(d) = rel(w) {
            let t = (4 * k) as i64 + d;
            if t >= 0 && (t as usize) / 4 < code.len() {
                branch_targets[(t as usize) / 4] = true;
            }
        }
    }
    let mut x17_is_st = false;
    // per guest instruction: everything its code destroyed so far (tails start from it)
    let mut by_rip: Vec<(u64, (bool, u32, u32))> = Vec::new();
    for (k, &w) in code.iter().enumerate() {
        let off = (4 * k) as u32;
        let idx = if ascending {
            while cursor < bounds.len() && bounds[cursor].0 <= off {
                cursor += 1;
            }
            cursor.checked_sub(1)
        } else {
            bound_index(bounds, off)
        };
        let Some(idx) = idx else { continue };
        if Some(idx) != cur {
            let prev = cur;
            if let Some(c) = prev.filter(|&c| bounds[c].0 < fin && record(states, c).is_some()) {
                let rip = bounds[c].1;
                match by_rip.iter_mut().find(|e| e.0 == rip) {
                    Some(e) => e.1 = (e.1.0 | killed.0, e.1.1 | killed.1, e.1.2 | killed.2),
                    None => by_rip.push((rip, killed)),
                }
            }
            cur = Some(idx);
            x17_is_st = false;
            killed = if off >= fin {
                by_rip
                    .iter()
                    .find(|e| e.0 == bounds[idx].1)
                    .map_or((false, 0, 0), |e| e.1)
            } else if prev.is_some_and(|c| {
                c + 1 == idx
                    && bounds[c].0 < off
                    && bounds[c].1 == bounds[idx].1
                    && record(states, c).is_some()
                    && falls_through(k - 1)
                    && !branched_from_outside(bounds[c].0 as usize / 4, k, off)
            }) {
                // Fall-through continuation of the same instruction (e.g. carrier_save's
                // mid-instruction record): keep what its first half destroyed.
                killed
            } else {
                (false, 0, 0)
            };
            open = off < fin || bounds[idx].0 >= fin;
        }
        if off >= fin && !open {
            continue;
        }
        let mut fx = if fpcr.contains(&off) {
            Fx {
                nzcv: true,
                x: 1 << 16 | 1 << 17 | 1 << 30,
                ..Fx::default()
            }
        } else {
            effects(w)
        };
        if branch_targets[k] {
            x17_is_st = false;
        }
        if w == ADD_X17_ST_MM0 {
            // ADD X17, X28 (ST), #mm_off(0) (sh = 0)
            x17_is_st = true;
        } else if x17_is_st
            && ((w & 0xffc0_03e0) == 0x6d00_0220 || (w & 0xffc0_03e0) == 0x6d40_0220)
            && ((w >> 15) & 0x7f) <= 6
        {
            // STP D / LDP D [X17, #0..=48] (no writeback, within EXACT_M [u64; 8]):
            // CpuState memory, cannot fault
            fx.raises = false;
        } else {
            x17_is_st = false;
        }
        let exit = exits.contains(&off);
        if off < fin {
            for &(_, _, k) in back.iter().filter(|b| b.0 == off && b.1 == bounds[idx].1) {
                killed = (killed.0 | k.0, killed.1 | k.1, killed.2 | k.2);
            }
        }
        if let Some(st) = record(states, idx) {
            let (n, x, v) = st.named();
            let mut eager = None;
            let what = if fx.call || fx.exit || exit {
                Some("a call or exit under a non-canonical record")
            } else if fx.raises && ((n && killed.0) || x & killed.1 != 0 || v & killed.2 != 0) {
                Some("a raising word after one that destroyed recorded state")
            } else if off < fin
                && let Some(d) = rel(w).filter(|&d| d < 0)
                && let Some(t) = off
                    .checked_add_signed(d as i32)
                    .filter(|&t| t >= bounds[idx].0)
                && ((n && killed.0) || x & killed.1 != 0 || v & killed.2 != 0)
                && code[t as usize / 4..=k].iter().any(|&b| effects(b).raises)
            {
                // (an instruction's own loop: a later iteration's raising word sees the
                // registers an earlier one destroyed, which its start's record does not name)
                eager = Some(bounds[idx].1);
                Some("a loop that destroys recorded state before its raising words run again")
            } else if off < fin
                && let Some(t) = fwd(w, off).filter(|&t| t < fin)
                && bound_index(bounds, t).is_some_and(|j| {
                    j > idx && bounds[j].1 == bounds[idx].1 && record(states, j).is_none()
                })
            {
                eager = Some(bounds[idx].1);
                Some("a branch past the state point that made its record canonical")
            } else {
                None
            };
            if let Some(what) = what {
                let from = bounds[idx].0 as usize / 4;
                let words = &code[from..code.len().min(from.max(k) + 8)];
                return Err(CheckErr {
                    eager,
                    msg: if explain {
                        format!(
                            "{what}: word {w:08x} at +{off:#x}, guest {:#x} (bounds entry {idx}), record {st:?}, destroyed nzcv {} x {:#x} v {:#x}; the entry's words from +{:#x}: {words:08x?}",
                            bounds[idx].1,
                            killed.0,
                            killed.1,
                            killed.2,
                            4 * from
                        )
                    } else {
                        String::new()
                    },
                });
            }
        }
        killed = (killed.0 | fx.nzcv, killed.1 | fx.x, killed.2 | fx.v);
        if off >= fin && (exit || fx.exit || w & 0xfc00_0000 == 0x1400_0000) {
            open = false;
        }
    }
    Ok(())
}

impl super::Jit {
    /// The guest instruction of host `pc` and its record (None: canonical): in a live block,
    /// or with `dead` also in a dropped block of this cache or of the cache retired last. A
    /// `pc` in a patch arena (an access the alignment back-patch moved) is its origin's with
    /// [`super::Config::statemap`]; killed, the fault mapping is the old one (no instruction).
    /// The LSE atomic of a split-lock stub (fault.rs `lock_split_stub`: a B on either side) is
    /// its origin's either way.
    /// Called from the signal handler with the Jit's lock held: no allocation.
    pub(crate) fn insn_at(&self, pc: usize, dead: bool) -> Option<(u64, Option<&InsnState>)> {
        let is_b = |at: usize| {
            // SAFETY: a word next to `pc`, which patch_origin found in a patch arena: the arena
            // follows its cache's code in one mapping, and a stub never sits at its end.
            let w = unsafe { std::ptr::read_volatile(at as *const u32) };
            w & 0xfc00_0000 == 0x1400_0000
        };
        let pc = match self.patch_origin(pc) {
            Some(o) if self.cfg.statemap || (is_b(pc - 4) && is_b(pc + 4)) => o,
            _ => pc,
        };
        let live = || {
            let (_, &rip) = self.by_host.range(..=pc).next_back()?;
            let b = self.blocks.get(&rip)?;
            if pc < b.host || pc >= b.host + b.host_len {
                return None;
            }
            let i = bound_index(&b.bounds, (pc - b.host) as u32)?;
            Some((b.bounds[i].1, record(&b.states, i)))
        };
        live().or_else(|| {
            if !dead {
                return None;
            }
            std::iter::once(&self.dead)
                .chain(self.retired.iter().rev().map(|r| &r.dead))
                .find_map(|m| {
                    let (&host, d) = m.range(..=pc).next_back()?;
                    if pc >= host + d.0 {
                        return None;
                    }
                    let i = bound_index(&d.1, (pc - host) as u32)?;
                    Some((d.1[i].1, record(&d.2, i)))
                })
        })
    }

    /// [`Jit::insn_at`] (dropped blocks included) when the instruction has a record.
    #[allow(
        dead_code,
        reason = "the §3.2 interface (WP-B/C/E); fault.rs asks insn_at"
    )]
    pub(crate) fn state_at(&self, pc: usize) -> Option<(u64, &InsnState)> {
        match self.insn_at(pc, true)? {
            (rip, Some(st)) => Some((rip, st)),
            _ => None,
        }
    }

    /// [`Self::insn_at`] for a fault: an access in the patch arena is its origin's instruction
    /// with [`super::Config::statemap`] off too (no records then). Every misaligned ordered
    /// access runs there, the first time as well.
    pub(crate) fn access_at(&self, pc: usize, dead: bool) -> Option<(u64, Option<&InsnState>)> {
        self.insn_at(pc, dead)
            .or_else(|| self.insn_at(self.patch_origin(pc)?, dead))
    }

    /// The origin of host `pc` when it lies in a stub of a patch arena (fault.rs `plain_access`:
    /// three words, the last a B back to the word after the access it replaced), in this cache
    /// or a retired one.
    pub(crate) fn patch_origin(&self, pc: usize) -> Option<usize> {
        const STUB: usize = 12;
        std::iter::once(&self.cache)
            .chain(self.units.iter().map(|u| &u.cache))
            .chain(self.retired.iter().map(|r| &r.cache))
            .find_map(|c| {
                let arena = c.base + c.size;
                if pc < arena || pc >= arena + super::cache::PATCH_ARENA {
                    return None;
                }
                let back = arena + (pc - arena) / STUB * STUB + 8;
                if back + 4 > arena + super::cache::PATCH_ARENA {
                    return None;
                }
                // SAFETY: inside the arena's mapping (its stubs are written whole under the
                // lock this caller holds; an unused one reads zero, which is no branch).
                let w = unsafe { std::ptr::read_volatile(back as *const u32) };
                if w & 0xfc00_0000 != 0x1400_0000 {
                    return None;
                }
                let imm = ((((w & 0x03ff_ffff) << 6) as i32) >> 6) as isize * 4;
                let origin = back.checked_add_signed(imm)?.checked_sub(4)?;
                (origin >= c.base && origin < arena).then_some(origin)
            })
    }

    /// [`super::Config::lock_faultsplit`]: the split-lock helper path of the locked operation
    /// whose LSE atomic is at host `pc` (in a live block, or in a dropped one of this cache or
    /// any retired cache, whose code stays in place): the address of its marker, where
    /// that path starts, and the scratch register the marker names
    /// (`translate::split_marker`). None when the first B.NV after `pc` in the words of the same
    /// guest instruction is not followed by a marker, or there is none. Called from the signal
    /// handler with the Jit's lock held: no allocation.
    pub(crate) fn lock_split_at(&self, pc: usize) -> Option<(usize, u32)> {
        let end_of = |host: usize, len: usize, bounds: &[(u32, u64)]| {
            if pc < host || pc >= host + len {
                return None;
            }
            let i = bound_index(bounds, (pc - host) as u32)?;
            Some(host + bounds.get(i + 1).map_or(len, |b| b.0 as usize))
        };
        let live = || {
            let (_, &rip) = self.by_host.range(..=pc).next_back()?;
            let b = self.blocks.get(&rip)?;
            end_of(b.host, b.host_len, &b.bounds)
        };
        let end = live().or_else(|| {
            std::iter::once(&self.dead)
                .chain(self.retired.iter().rev().map(|r| &r.dead))
                .find_map(|m| {
                    let (&host, d) = m.range(..=pc).next_back()?;
                    end_of(host, d.0, &d.1)
                })
        })?;
        // SAFETY: words of one instruction's code in a block of this cache or a retired one
        // (the Jit's lock is held; a dropped block's code is never reused, and each retired
        // cache stays mapped while its `dead` map is in `self.retired`: Jit::reclaim drops
        // both together before it unmaps the cache).
        let word = |at: usize| unsafe { std::ptr::read_volatile(at as *const u32) };
        let mut at = pc + 4;
        while at + 4 < end {
            if super::translate::is_b_nv(word(at)) {
                return super::translate::split_marker(word(at + 4)).map(|r| (at + 4, r));
            }
            at += 4;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::a64::Asm;

    fn fx_of(f: impl FnOnce(&mut Asm)) -> Fx {
        let mut a = Asm::new();
        f(&mut a);
        assert_eq!(a.code.len(), 1, "one word");
        effects(a.code[0])
    }

    #[test]
    fn effects_of_the_words_tier1_emits() {
        // flag writers, and writes of the destination only
        let f = fx_of(|a| a.adds(true, 3, 4, 5));
        assert!(f.nzcv && f.x == 1 << 3 && !f.raises);
        let f = fx_of(|a| a.add(true, 3, 4, 5));
        assert!(!f.nzcv && f.x == 1 << 3);
        let f = fx_of(|a| a.subs(true, 31, 16, 17));
        assert!(f.nzcv && f.x == 0);
        let f = fx_of(|a| {
            a.ands_imm(false, 9, 10, 0xff);
        });
        assert!(f.nzcv && f.x == 1 << 9);
        let f = fx_of(|a| {
            a.and_imm(false, 9, 10, 0xff);
        });
        assert!(!f.nzcv && f.x == 1 << 9);
        let f = fx_of(|a| a.adds_imm(true, 2, 2, 1));
        assert!(f.nzcv && f.x == 1 << 2);
        let f = fx_of(|a| a.movz(true, 17, 3, 0));
        assert!(!f.nzcv && f.x == 1 << 17);
        // loads raise through a guest address, not through CpuState, the data area or sp
        let f = fx_of(|a| a.ldr_uoff(8, 9, 1, 8));
        assert!(f.raises && f.x == 1 << 9);
        let f = fx_of(|a| a.ldr_uoff(8, 9, super::super::ST, 8));
        assert!(!f.raises && f.x == 1 << 9);
        let f = fx_of(|a| a.ldr_uoff(8, 16, super::super::TBL, 8));
        assert!(!f.raises);
        let f = fx_of(|a| a.stur(8, 9, 15, -8));
        assert!(f.raises && f.x == 0 && !f.nzcv);
        let f = fx_of(|a| a.ldp(9, 10, 17, 16));
        assert!(f.raises && f.x == (1 << 9 | 1 << 10));
        let f = fx_of(|a| a.blr(16));
        assert!(f.call && f.raises && f.nzcv);
        let f = fx_of(|a| a.cmp(true, 9, 16));
        assert!(f.nzcv && f.x == 0);
    }

    #[test]
    fn effects_of_fixed_encodings() {
        // BL, BR, RET, MSR NZCV, MRS
        assert!(effects(0x9400_0010).call);
        assert!(effects(0xd61f_0200).exit);
        assert!(effects(0xd65f_03c0).exit);
        assert!(effects(0xd51b_4200).nzcv);
        assert_eq!(effects(0xd53b_4209).x, 1 << 9);
        // FCMP d0, d1; FADD d0, d1, d2; FMOV d0, d1; MOVI v24.2d, #0; UMOV w9, v1.s[1]
        let f = effects(0x1e61_2000);
        assert!(f.nzcv && f.raises);
        let f = effects(0x1e62_2820);
        assert!(f.raises && f.v == 1);
        let f = effects(0x1e60_4020);
        assert!(!f.raises && f.v == 1);
        let f = effects(0x6f00_e418);
        assert!(!f.raises && f.v == 1 << 24);
        let f = effects(0x0e0c_3c29);
        assert!(!f.raises && f.x == 1 << 9);
        // LDR q24, [x28, #64] (CpuState): no raise; STP q24, q25, [x9]: raises
        let f = effects(0x3dc0_1398);
        assert!(!f.raises && f.v == 1 << 24, "{f:?}");
        let f = effects(0xad00_6538);
        assert!(f.raises && f.v == 0);
        // integer Advanced SIMD never raises (WP-C's register-only AVX2 forms); the
        // floating-point forms do
        for w in [
            0x4ea1_842c, // ADD v12.4s
            0x4e64_1c65, // BIC v5.16b
            0x6f78_0513, // USHR v19.2d, #8
            0x6f18_0513, // USHR .4s
            0x4ea0_9820, // CMEQ #0
            0x4ea2_3420, // CMGT
            0x4ea0_b820, // ABS
            0x4ea2_6420, // SMAX
            0x4ea2_9c20, // MUL
            0x4fa2_8020, // MUL by element
            0x0e61_2820, // XTN
            0x6eb0_a820, // UMAXV
            0x2ea2_c020, // UMULL
            0x0ee2_e020, // PMULL
            0x4e28_4820, // AESE
            0x4e28_6820, // AESMC
            0x4e62_0c20, // SQADD
            0x5ee2_8420, // ADD d0
            0x7f7d_0420, // USHR d0
            0x4e82_1820, // UZP1
            0x5ef1_b820, // ADDP d0
            0x4fa2_c020, // SQDMULH by element
            0x6fa2_4020, // MLS by element
        ] {
            let f = effects(w);
            assert!(!f.raises && f.v == 1 << (w & 31), "{w:#010x}: {f:?}");
        }
        for w in [
            0x4e22_d420, // FADD .4s
            0x4fa2_1020, // FMLA by element
            0x4fa2_9020, // FMUL by element
            0x4ea1_b820, // FCVTZS
            0x4e21_8820, // FRINTN
            0x4f3d_e420, // SCVTF #3 (fixed point)
            0x6e30_f820, // FMAXV
            0x4ea0_d820, // FCMEQ #0.0
            0x6ea2_e420, // FCMGT
            0x4e62_f420, // FMAX .2d
            0x4e42_1420, // FADD .8h
            0x0e21_6820, // FCVTN
            0x0e61_7820, // FCVTL
            0x1e22_2820, // FADD s0
            0x1e61_c020, // FSQRT d0
            0x1f42_0c20, // FMADD d0
            0x7e30_d820, // FADDP s0 (tier 1's DPPS)
            0x7e70_f820, // FMAXP d0
            0x4f92_4020, // FMLSL by element
            0x6f92_8020, // FMLAL2 by element
            0x6f92_c020, // FMLSL2 by element
            0xd420_0000, // BRK
            0xd400_0001, // SVC
            0x0000_0000, // UDF
        ] {
            assert!(effects(w).raises, "{w:#010x}");
        }
        // CCMP x9, #0, #0, eq
        assert!(effects(0xfa40_0920).nzcv);
        // ADCS x9, x9, x10; SETF8 w9
        let f = effects(0xba0a_0129);
        assert!(f.nzcv && f.x == 1 << 9);
        let f = effects(0x3a00_092d);
        assert!(f.nzcv && f.x == 0);
    }

    fn nzcv_rec(kind: u64, res: Loc, aux: Loc) -> InsnState {
        InsnState {
            flags: FlagsAt::Nzcv {
                kind: kind as u8,
                size: 4,
                res,
                aux,
            },
            ..InsnState::CANONICAL
        }
    }

    #[test]
    fn the_check_finds_a_raise_after_a_destroyed_record() {
        // instruction 0 at +0: adds (destroys NZCV), then a load through x1 (raises)
        let mut a = Asm::new();
        a.adds(true, 3, 4, 5);
        a.ldr_uoff(8, 9, 1, 0);
        let bounds = [(0u32, 0x1000u64)];
        let rec = nzcv_rec(flags::SUB, Loc::Reserved(14), Loc::Reserved(17));
        let err = check(&a.code, &bounds, &[(0, rec)], &[], &[], 8, true)
            .expect_err("NZCV destroyed before the load");
        assert!(err.msg.contains("destroyed"), "{err}");
        // the same record, the load first: clean
        let mut a = Asm::new();
        a.ldr_uoff(8, 9, 1, 0);
        a.adds(true, 3, 4, 5);
        assert!(check(&a.code, &bounds, &[(0, rec)], &[], &[], 8, true).is_ok());
        // a record register overwritten, then the load
        let mut a = Asm::new();
        a.movz(true, 17, 1, 0);
        a.ldr_uoff(8, 9, 1, 0);
        assert!(check(&a.code, &bounds, &[(0, rec)], &[], &[], 8, true).is_err());
        // a state point (a second bounds entry, no record) before the load: clean
        let bounds2 = [(0u32, 0x1000u64), (4, 0x1000)];
        assert!(check(&a.code, &bounds2, &[(0, rec)], &[], &[], 8, true).is_ok());
        // a branch over the state point (a helper skipped on one path): the target is not
        // canonical on the path that branched
        let mut a = Asm::new();
        a.e(0x3400_0049);
        a.blr(16);
        a.ldr_uoff(8, 9, 1, 0);
        let bounds5 = [(0u32, 0x1000u64), (4, 0x1000)];
        let err =
            check(&a.code, &bounds5, &[(0, rec)], &[], &[], 12, true).expect_err("CBZ over it");
        assert!(err.msg.contains("state point"), "{err}");
        // the record made in force again where the paths join: clean
        let bounds6 = [(0u32, 0x1000u64), (4, 0x1000), (8, 0x1000)];
        assert!(check(&a.code, &bounds6, &[(0, rec), (2, rec)], &[], &[], 12, true).is_ok());
        // a helper call under a record, and an exit word
        let mut a = Asm::new();
        a.blr(16);
        assert!(check(&a.code, &bounds, &[(0, rec)], &[], &[], 4, true).is_err());
        let mut a = Asm::new();
        a.e(0x1400_0000);
        assert!(check(&a.code, &bounds, &[(0, rec)], &[0], &[], 4, true).is_err());
        assert!(check(&a.code, &bounds, &[(0, rec)], &[], &[], 4, true).is_ok());
        // a pool register holding a dirty upper half, reused before a store
        let mut ymm = InsnState {
            ymm_dirty: 1 << 3,
            ..InsnState::CANONICAL
        };
        ymm.ymm_reg[3] = 25;
        let mut a = Asm::new();
        a.e(0x6f00_e419);
        a.stur(8, 9, 15, -8);
        assert!(check(&a.code, &bounds, &[(0, ymm)], &[], &[], 8, true).is_err());
        // malformed: an unknown kind, a pool register out of the pool
        let bad = nzcv_rec(flags::SHL, Loc::Reserved(14), Loc::None);
        assert!(check(&[0], &bounds, &[(0, bad)], &[], &[], 4, true).is_err());
        let mut bad = ymm;
        bad.ymm_reg[3] = 7;
        assert!(check(&[0], &bounds, &[(0, bad)], &[], &[], 4, true).is_err());
    }

    #[test]
    fn tails_carry_their_instructions_destroyed_state() {
        // main line: the instruction at +0 destroys NZCV and branches to its tail at +12 (after
        // fin, its own bounds entry for the same guest address), which loads
        let rec = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        let mut a = Asm::new();
        a.adds(true, 3, 4, 5);
        a.e(0x1400_0002);
        a.e(0x1400_0000);
        a.ldr_uoff(8, 9, 1, 0);
        let bounds = [(0u32, 0x1000u64), (8, 0x1003), (12, 0x1000)];
        let states = [(0, rec), (2, rec)];
        assert!(check(&a.code, &bounds, &states, &[], &[], 12, true).is_err());
        // the tail without a record (it made the state canonical first): clean
        assert!(check(&a.code, &bounds, &states[..1], &[], &[], 12, true).is_ok());
        // code of the instruction after its state point (canonical: a block-end flush, a link
        // slot, words that destroy everything) does not reach the tail: clean
        let mut t = Asm::new();
        t.e(0x1400_0004);
        t.e(0x9400_0000);
        t.e(0);
        t.e(0x1400_0000);
        t.ldr_uoff(8, 9, 1, 0);
        let bounds2 = [(0u32, 0x1000u64), (4, 0x1000), (16, 0x1000)];
        assert!(check(&t.code, &bounds2, &[(0, rec), (2, rec)], &[], &[], 16, true).is_ok());
        // nor does a sibling tail's: the second tail starts from the main line alone
        let mut t = Asm::new();
        t.e(0x1400_0003);
        t.e(0x1400_0000);
        t.adds(true, 3, 4, 5);
        t.e(0x1400_0000);
        t.ldr_uoff(8, 9, 1, 0);
        let bounds3 = [(0u32, 0x1000u64), (8, 0x1000), (16, 0x1000)];
        let three = [(0, rec), (1, rec), (2, rec)];
        assert!(check(&t.code, &bounds3, &three, &[], &[], 8, true).is_ok());
        // an instruction's own loop (REP CMPS): a CMP between its load and its back edge
        let mut t = Asm::new();
        t.ldr_uoff(8, 9, 1, 0);
        t.cmp(true, 9, 16);
        t.e(0x54ff_ffc1);
        let bounds_l = [(0u32, 0x1000u64)];
        let err = check(&t.code, &bounds_l, &[(0, rec)], &[], &[], 12, true).expect_err("loop");
        assert!(err.eager.is_some() && err.msg.contains("loop"), "{err}");
        // a loop that destroys nothing the record names: clean
        let mut t = Asm::new();
        t.ldr_uoff(8, 9, 1, 0);
        t.add(true, 3, 3, 4);
        t.e(0x54ff_ffc1);
        assert!(check(&t.code, &bounds_l, &[(0, rec)], &[], &[], 12, true).is_ok());
        // a tail that destroys NZCV and returns into its instruction before a load: caught
        let mut t = Asm::new();
        t.e(0x1400_0003);
        t.ldr_uoff(8, 9, 1, 0);
        t.e(0x1400_0000);
        t.adds(true, 3, 4, 5);
        t.e(0x17ff_fffd);
        let bounds4 = [(0u32, 0x1000u64), (12, 0x1000)];
        let two = [(0, rec), (1, rec)];
        let err = check(&t.code, &bounds4, &two, &[], &[], 12, true).expect_err("the tail's ADDS");
        assert!(err.msg.contains("destroyed"), "{err}");
        // out-of-line code after fin that no bounds entry opened is not checked
        let bounds = [(0u32, 0x1000u64), (8, 0x1003)];
        assert!(check(&a.code, &bounds, &states[..1], &[], &[], 12, true).is_ok());
    }

    #[test]
    fn independent_inline_copy_does_not_inherit_destroyed_state() {
        // Two inline copies of the same guest rip (e.g. a region diamond or unit tail_dup):
        // copy 0 destroys NZCV and branches away; copy 1 raises before destroying anything.
        let rec = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        let mut a = Asm::new();
        a.adds(true, 3, 4, 5);
        a.e(0x1400_0004); // b +16
        a.ldr_uoff(8, 9, 1, 0);
        a.adds(true, 3, 4, 5);
        let bounds = [(0u32, 0x1000u64), (8, 0x1000)];
        let states = [(0, rec), (1, rec)];
        assert!(check(&a.code, &bounds, &states, &[], &[], 16, true).is_ok());
    }

    #[test]
    fn same_instruction_fallthrough_continuation_inherits_destroyed_state() {
        // Mid-instruction record transition reached by straight-line fall-through (e.g.
        // carrier_save switching flags to FlagsAt::Stored while keeping ymm_dirty): if the
        // first half destroyed a dirty pool register and the second half raises, check catches it.
        let mut rec0 = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        rec0.ymm_dirty = 1 << 3;
        rec0.ymm_reg[3] = 25;
        let rec1 = InsnState {
            flags: FlagsAt::Stored,
            ..rec0
        };
        let mut a = Asm::new();
        a.adds(true, 3, 4, 5); // destroys NZCV (allowed under rec1: FlagsAt::Stored)
        a.e(0x6f00_e419); // movi v25.2d, #0 (destroys dirty v25)
        a.stur(8, 9, 15, -8); // raises under rec1
        let bounds = [(0u32, 0x1000u64), (8, 0x1000)];
        let states = [(0, rec0), (1, rec1)];
        let err = check(&a.code, &bounds, &states, &[], &[], 12, true)
            .expect_err("dirty v25 destroyed before continuation store");
        assert!(err.msg.contains("destroyed"), "{err}");
    }

    /// A signal frame as macOS writes it: `__darwin_mcontext64`.
    #[cfg(target_os = "macos")]
    struct Frame {
        mc: Box<libc::__darwin_mcontext64>,
    }

    #[cfg(target_os = "macos")]
    impl Frame {
        fn new() -> Frame {
            // SAFETY: `__darwin_mcontext64` is a plain C struct of integers/arrays.
            let mc = unsafe { std::mem::zeroed() };
            Frame { mc: Box::new(mc) }
        }
        fn mc(&mut self) -> Mc {
            &raw mut *self.mc
        }
    }

    /// A signal frame as Linux writes it: the ucontext, an fpsimd record in __reserved.
    #[cfg(target_os = "linux")]
    struct Frame {
        buf: Box<[u64]>,
    }

    #[cfg(target_os = "linux")]
    impl Frame {
        fn new() -> Frame {
            let n = std::mem::size_of::<libc::ucontext_t>() / 8 + 1024;
            let mut f = Frame {
                buf: vec![0u64; n].into_boxed_slice(),
            };
            // SAFETY: inside the buffer: the mcontext's __reserved area (offset 288 of the
            // sigcontext) gets the fpsimd record's header (magic, size 528)
            unsafe {
                let mc = &raw mut (*(f.buf.as_mut_ptr() as *mut libc::ucontext_t)).uc_mcontext;
                let base = (mc as *mut u8).add(288) as *mut u32;
                *base = 0x4650_8001;
                *base.add(1) = 528;
            }
            f
        }
        fn mc(&mut self) -> Mc {
            // SAFETY: a frame laid out as the kernel's.
            unsafe { host::from_ctx(self.buf.as_mut_ptr() as *mut libc::c_void, std::ptr::null()) }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_rebuilds_flags_and_upper_halves() {
        let mut f = Frame::new();
        let mc = f.mc();
        // SAFETY: the frame above (for every apply_state below too).
        unsafe {
            let ss = &mut *host::ss(mc);
            ss.__x[14] = 0x80;
            ss.__x[17] = 0x13;
            ss.__x[6] = 7;
            ss.__x[7] = 9;
            // N=1 Z=0 C=1 V=1
            ss.__cpsr = 0b1011 << 28;
            let ns = &mut *host::ns(mc);
            ns.__v[25] = (0x1111u128 << 64) | 0x2222;
        }
        let mut c = CpuState::default();
        c.flags.set_rflags(fl::DF);
        // SUB: CF is !C, AF from (aux ^ res) bit 4, PF of 0x80 (one bit set: odd, so clear)
        let rec = nzcv_rec(flags::SUB, Loc::Reserved(14), Loc::Reserved(17));
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        let r = c.flags.rflags();
        assert_eq!(
            r & (fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF | fl::DF),
            fl::AF | fl::SF | fl::OF | fl::DF,
            "{r:#x}"
        );
        // ADD: CF is C; AF dead
        let rec = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        assert_eq!(c.flags.rflags() & (fl::CF | fl::AF), fl::CF);
        // LOGIC: CF = OF = AF = 0
        let rec = nzcv_rec(flags::LOGIC, Loc::Reserved(14), Loc::Reserved(17));
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        assert_eq!(c.flags.rflags() & (fl::CF | fl::OF | fl::AF), 0);
        // INC: CF from the stored record (a SUB that borrowed), OF from V
        c.flags.set(flags::SUB, 4, 0xffff_ffff, 0, 1);
        let rec = nzcv_rec(flags::INC, Loc::Reserved(14), Loc::Imm(0x7f ^ 1));
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        assert!(c.flags.cf() && c.flags.of());
        // Pending: the record is the producer's
        let rec = InsnState {
            flags: FlagsAt::Pending {
                kind: flags::ADD as u8,
                size: 1,
                res: Loc::Reserved(14),
                src1: Loc::Gp(6),
                src2: Loc::Imm(0x80),
            },
            ..InsnState::CANONICAL
        };
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        assert_eq!(c.flags.op, flags::ADD | 1 << 8);
        assert_eq!((c.flags.res, c.flags.src1, c.flags.src2), (0x80, 7, 0x80));
        // a pending DEC keeps the CF before it
        c.flags.set(flags::ADD, 1, 0, 0xff, 1);
        let rec = InsnState {
            flags: FlagsAt::Pending {
                kind: flags::DEC as u8,
                size: 4,
                res: Loc::Reserved(14),
                src1: Loc::Gp(7),
                src2: Loc::Imm(1),
            },
            ..InsnState::CANONICAL
        };
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &rec) };
        assert!(c.flags.cf());
        assert_eq!(c.flags.op, flags::DEC | 4 << 8);
        // upper halves: one in a pool register, one zeroed; the others untouched
        c.ymmh[2] = [5, 5];
        c.ymmh[3] = [6, 6];
        c.ymmh[4] = [7, 7];
        let mut ymm = InsnState {
            ymm_dirty: 1 << 2 | 1 << 3,
            ..InsnState::CANONICAL
        };
        ymm.ymm_reg[2] = 25;
        ymm.ymm_reg[3] = YMM_ZERO;
        assert!(ymm.well_formed());
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &ymm) };
        assert_eq!(c.ymmh[2], [0x2222, 0x1111]);
        assert_eq!(c.ymmh[3], [0, 0]);
        assert_eq!(c.ymmh[4], [7, 7]);
    }

    /// OPT-X64 S1 VRA: `ymm_reg` and `mm_reg` accept v18..v31 (testing boundary 18 and 23) and
    /// apply them accurately, while rejecting v17.
    #[test]
    fn vra_pool_regs_well_formed_and_applied() {
        let mut f = Frame::new();
        let mc = f.mc();
        // SAFETY: the frame above.
        unsafe {
            let ns = &mut *host::ns(mc);
            ns.__v[18] = (0xaaaa_1801u128 << 64) | 0xbbbb_1800;
            ns.__v[23] = (0xcccc_2301u128 << 64) | 0xdddd_2300;
        }
        let mut st = InsnState {
            ymm_dirty: (1 << 0) | (1 << 5),
            mm_dirty: (1 << 1) | (1 << 6),
            ..InsnState::CANONICAL
        };
        st.ymm_reg[0] = 18;
        st.ymm_reg[5] = 23;
        st.mm_reg[1] = 18;
        st.mm_reg[6] = 23;
        assert!(st.well_formed());
        let mut c = CpuState::default();
        // SAFETY: the frame above.
        unsafe { apply_state(&mut c, mc, &st) };
        assert_eq!(c.ymmh[0], [0xbbbb_1800, 0xaaaa_1801]);
        assert_eq!(c.ymmh[5], [0xdddd_2300, 0xcccc_2301]);
        assert_eq!(c.x87.exact_m[1], 0xbbbb_1800);
        assert_eq!(c.x87.exact_m[6], 0xdddd_2300);

        // v17 is below the pool (VT/VB scratch) and must be rejected for both YMM and MMX.
        let mut bad_ymm = InsnState {
            ymm_dirty: 1 << 0,
            ..InsnState::CANONICAL
        };
        bad_ymm.ymm_reg[0] = 17;
        assert!(!bad_ymm.well_formed());

        let mut bad_mm = InsnState {
            mm_dirty: 1 << 0,
            ..InsnState::CANONICAL
        };
        bad_mm.mm_reg[0] = 17;
        assert!(!bad_mm.well_formed());
    }

    /// A live block with a record, an access the alignment back-patch moved into the patch
    /// arena (its fault maps to the origin's instruction and record), and the same block dropped
    /// (its records stay beside its bounds).
    #[test]
    fn records_are_found_in_live_dead_and_patched_code() {
        use crate::jit::{Block, Config, Jit};
        let mut j = Jit::new(Config {
            statemap: true,
            ..Config::default()
        });
        let g = 0x40_0000u64;
        let host = j.cache.cursor();
        let rec = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        j.blocks.insert(
            g,
            Block {
                host,
                guest_lo: g,
                guest_end: g + 8,
                incoming: Vec::new(),
                host_len: 64,
                bounds: vec![(0, g), (16, g + 3), (40, g + 3)],
                states: vec![(1, rec)],
                deps: Vec::new(),
                hash: 0,
                zone: None,
                bcond_slots: Box::new([]),
                conts: Box::new([]),
                ics: Box::new([]),
                ic_skips: Box::new([]),
                loops: false,
                pure_ret_leaf: false,
                ahead: Box::new([]),
                unit: false,
                region: false,
                canon: false,
                cached: false,
                inl_big: Box::new([]),
                dead_check_end: 0,
            },
        );
        j.by_host.insert(host, g);
        assert_eq!(j.insn_at(host + 4, false), Some((g, None)));
        assert_eq!(j.insn_at(host + 20, false), Some((g + 3, Some(&rec))));
        // (a state point: the same instruction, canonical from there)
        assert_eq!(j.insn_at(host + 44, false), Some((g + 3, None)));
        assert_eq!(j.state_at(host + 20), Some((g + 3, &rec)));
        assert_eq!(j.state_at(host + 44), None);
        // the access at +24 moved into the patch arena: [access, fence, B back to +28]
        let origin = host + 24;
        let stub = j.cache.push_patch(&[0, 0, 0]).expect("arena room");
        let back = crate::jit::a64::b_word(stub + 8, origin + 4);
        j.cache.write(stub, &[0xf940_0129, 0xd503_39bf, back]);
        assert_eq!(j.patch_origin(stub), Some(origin));
        assert_eq!(j.patch_origin(stub + 4), Some(origin));
        assert_eq!(j.patch_origin(stub + 12), None, "an unused stub");
        assert_eq!(j.patch_origin(host + 24), None, "not in the arena");
        assert_eq!(j.insn_at(stub, false), Some((g + 3, Some(&rec))));
        // STATEMAP killed: the old fault mapping, no instruction in the arena
        j.cfg.statemap = false;
        assert_eq!(j.insn_at(stub, false), None);
        assert_eq!(j.insn_at(host + 20, false), Some((g + 3, Some(&rec))));
        j.cfg.statemap = true;
        // dropped: found only with dead, record and all
        let mut b = j.blocks.remove(&g).expect("the block");
        j.by_host.remove(&host);
        j.dead.insert(
            host,
            (
                b.host_len,
                std::mem::take(&mut b.bounds),
                std::mem::take(&mut b.states),
                b.dead_check_end,
            ),
        );
        assert_eq!(j.insn_at(host + 20, false), None);
        assert_eq!(j.insn_at(host + 20, true), Some((g + 3, Some(&rec))));
        assert_eq!(j.insn_at(stub + 4, true), Some((g + 3, Some(&rec))));
        assert_eq!(j.insn_at(host + 64, true), None, "past its code");
    }

    #[test]
    fn records_are_found_by_bounds_index() {
        let s = [(1u32, InsnState::CANONICAL), (4, InsnState::CANONICAL)];
        assert!(record(&s, 1).is_some() && record(&s, 4).is_some());
        assert!(record(&s, 0).is_none() && record(&s, 3).is_none());
        let b = [(0u32, 1u64), (8, 2), (4, 3)];
        assert_eq!(bound_index(&b, 9), Some(2));
        assert_eq!(bound_index(&b, 5), Some(2));
        assert_eq!(bound_index(&b, 3), Some(0));
    }

    #[test]
    fn apply_rebuilds_imul_and_test_imm_and_shift_pending() {
        let mut regs = [0u64; 31];
        regs[1] = 0x7fff_ffff;
        regs[2] = 2;
        regs[3] = 0x0000_0381;
        regs[5] = 2;
        regs[6] = 0x8000_0001;
        let val = |l: Loc| match l {
            Loc::None => 0,
            Loc::Gp(r) | Loc::Reserved(r) => regs[r as usize],
            Loc::Imm(v) => v,
        };
        let mut c = CpuState::default();
        c.flags.set_rflags(fl::DF);

        // Imul (32-bit overflow): 0x7fff_ffff * 2 -> CF=OF=SF=1, ZF=PF=AF=0, DF preserved
        apply_flags(
            &mut c,
            0,
            &val,
            FlagsAt::Imul {
                size: 4,
                src1: Loc::Gp(1),
                src2: Loc::Gp(2),
            },
        );
        assert_eq!(c.flags.op, flags::MATERIALIZED);
        assert_eq!(
            c.flags.rflags() & (fl::ARITH | fl::DF),
            fl::CF | fl::OF | fl::SF | fl::DF
        );

        // TestImm low byte (shift=0, imm=0x80): 0x0381 & 0x80 = 0x80 -> SF=1, ZF=0, PF=0, CF=OF=AF=0
        apply_flags(
            &mut c,
            0,
            &val,
            FlagsAt::TestImm {
                size: 1,
                shift: 0,
                src: Loc::Gp(3),
                imm: 0x80,
            },
        );
        assert_eq!(c.flags.rflags() & (fl::ARITH | fl::DF), fl::SF | fl::DF);

        // TestImm High8 (shift=8, imm=1): (0x0381 >> 8) & 1 = 1 -> ZF=0, SF=0, PF=0
        apply_flags(
            &mut c,
            0,
            &val,
            FlagsAt::TestImm {
                size: 1,
                shift: 8,
                src: Loc::Gp(3),
                imm: 1,
            },
        );
        assert_eq!(c.flags.rflags() & (fl::ARITH | fl::DF), fl::DF);

        // Pending SHL count=1 on 0x8000_0001 -> res=2, CF=1, OF=1, ZF=0, SF=0, PF=0
        apply_flags(
            &mut c,
            0,
            &val,
            FlagsAt::Pending {
                kind: flags::SHL as u8,
                size: 4,
                res: Loc::Gp(5),
                src1: Loc::Reserved(6),
                src2: Loc::Imm(1),
            },
        );
        assert_eq!(
            c.flags.rflags() & (fl::CF | fl::OF | fl::ZF | fl::SF | fl::PF | fl::DF),
            fl::CF | fl::OF | fl::DF
        );
    }

    #[test]
    fn well_formed_rejects_invalid_imul_test_imm_and_zero_shift() {
        let mk = |flags| InsnState {
            flags,
            ..InsnState::CANONICAL
        };
        // Valid records:
        assert!(
            mk(FlagsAt::Imul {
                size: 4,
                src1: Loc::Gp(1),
                src2: Loc::Imm(7)
            })
            .well_formed()
        );
        assert!(
            mk(FlagsAt::Imul {
                size: 8,
                src1: Loc::Reserved(6),
                src2: Loc::Gp(2)
            })
            .well_formed()
        );
        assert!(
            mk(FlagsAt::TestImm {
                size: 1,
                shift: 8,
                src: Loc::Gp(0),
                imm: 1
            })
            .well_formed()
        );
        assert!(
            mk(FlagsAt::Pending {
                kind: flags::SHL as u8,
                size: 4,
                res: Loc::Gp(0),
                src1: Loc::Reserved(6),
                src2: Loc::Imm(31)
            })
            .well_formed()
        );
        // Reserved FS2 still valid for statemap_shadow:
        assert!(
            mk(FlagsAt::Pending {
                kind: flags::SHR as u8,
                size: 8,
                res: Loc::Reserved(14),
                src1: Loc::Reserved(6),
                src2: Loc::Reserved(7)
            })
            .well_formed()
        );
        // Invalid Imul: size 1/2 or Loc::None:
        assert!(
            !mk(FlagsAt::Imul {
                size: 2,
                src1: Loc::Gp(1),
                src2: Loc::Gp(2)
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::Imul {
                size: 4,
                src1: Loc::None,
                src2: Loc::Gp(2)
            })
            .well_formed()
        );
        // Invalid TestImm: shift=8 with size!=1, shift=4, or Loc::None:
        assert!(
            !mk(FlagsAt::TestImm {
                size: 4,
                shift: 8,
                src: Loc::Gp(0),
                imm: 1
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::TestImm {
                size: 1,
                shift: 4,
                src: Loc::Gp(0),
                imm: 1
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::TestImm {
                size: 1,
                shift: 0,
                src: Loc::None,
                imm: 1
            })
            .well_formed()
        );
        // Invalid Pending shift: count 0, count out of range, or Loc::None:
        assert!(
            !mk(FlagsAt::Pending {
                kind: flags::SHL as u8,
                size: 4,
                res: Loc::Gp(0),
                src1: Loc::Reserved(6),
                src2: Loc::Imm(0)
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::Pending {
                kind: flags::SAR as u8,
                size: 4,
                res: Loc::Gp(0),
                src1: Loc::Reserved(6),
                src2: Loc::Imm(32)
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::Pending {
                kind: flags::SHR as u8,
                size: 8,
                res: Loc::Gp(0),
                src1: Loc::Reserved(6),
                src2: Loc::Imm(64)
            })
            .well_formed()
        );
        assert!(
            !mk(FlagsAt::Pending {
                kind: flags::SHL as u8,
                size: 4,
                res: Loc::Gp(0),
                src1: Loc::Reserved(6),
                src2: Loc::None
            })
            .well_formed()
        );
    }

    #[test]
    fn check_rejects_raise_after_clobber_of_imul_or_test_imm_src() {
        let imul_rec = InsnState {
            flags: FlagsAt::Imul {
                size: 4,
                src1: Loc::Gp(4),
                src2: Loc::Gp(5),
            },
            ..InsnState::CANONICAL
        };
        let test_rec = InsnState {
            flags: FlagsAt::TestImm {
                size: 1,
                shift: 0,
                src: Loc::Gp(4),
                imm: 1,
            },
            ..InsnState::CANONICAL
        };
        let bounds = [(0u32, 0x1000u64)];
        // Clobbering x4 before raising load [x1] must fail check() for both Imul and TestImm!
        let mut a = Asm::new();
        a.mov(true, 4, 3);
        a.ldr_uoff(8, 9, 1, 0);
        assert!(check(&a.code, &bounds, &[(0, imul_rec)], &[], &[], 8, true).is_err());
        assert!(check(&a.code, &bounds, &[(0, test_rec)], &[], &[], 8, true).is_err());
        // Writing an unrelated register x3 before raising load [x1] is clean:
        let mut b = Asm::new();
        b.mov(true, 3, 2);
        b.ldr_uoff(8, 9, 1, 0);
        assert!(check(&b.code, &bounds, &[(0, imul_rec)], &[], &[], 8, true).is_ok());
        assert!(check(&b.code, &bounds, &[(0, test_rec)], &[], &[], 8, true).is_ok());
    }

    #[test]
    fn x17_mmx_pair_tracker_enforces_imm_bounds_and_branch_targets() {
        const MM0_OFF: u32 = crate::state::off::X87 + crate::x87::x87off::EXACT_M;
        let add_x17_st = |imm12: u32| 0x9100_0391 | ((imm12 & 0xfff) << 10);
        let stp_d_x17 = |imm7: u32| 0x6d00_0220 | ((imm7 & 0x7f) << 15) | (25 << 10) | 24;
        // SUBS XZR, X0, X0: destroys NZCV (recorded by `st`).
        let kill_nzcv = 0xeb00_001fu32;
        let st = nzcv_rec(flags::ADD, Loc::Reserved(14), Loc::None);
        let bounds = [(0u32, 0x1000u64)];
        let states = [(0u32, st)];

        // 1. Valid: ADD X17, ST, #mm_off(0) + STP D [X17, #48] (imm7 = 6, MM6..MM7).
        let ok = [kill_nzcv, add_x17_st(MM0_OFF), stp_d_x17(6)];
        assert!(
            check(&ok, &bounds, &states, &[], &[], 12, false).is_ok(),
            "valid MMX pair flush at offset 48 must be non-raising"
        );

        // 2. Wrong immediate (mm_off(0) + 8): must remain raising and fail check.
        let bad_imm = [kill_nzcv, add_x17_st(MM0_OFF + 8), stp_d_x17(0)];
        assert!(
            check(&bad_imm, &bounds, &states, &[], &[], 12, false).is_err(),
            "ADD X17, ST with imm12 != mm_off(0) must not clear fx.raises"
        );

        // 3. Out-of-bounds positive offset (#56 -> imm7 = 7, writes past EXACT_M): must fail.
        let bad_hi = [kill_nzcv, add_x17_st(MM0_OFF), stp_d_x17(7)];
        assert!(
            check(&bad_hi, &bounds, &states, &[], &[], 12, false).is_err(),
            "STP D [X17, #56] past EXACT_M must not clear fx.raises"
        );

        // 4. Negative offset (#-8 -> imm7 = 0x7f): must fail.
        let bad_neg = [kill_nzcv, add_x17_st(MM0_OFF), stp_d_x17(0x7f)];
        assert!(
            check(&bad_neg, &bounds, &states, &[], &[], 12, false).is_err(),
            "STP D [X17, #-8] must not clear fx.raises"
        );

        // 5. Interior branch target landing on STP D resets x17_is_st: must fail.
        // Word 1: B.NE +8 (jumps to word 3 = STP D, skipping ADD X17 at word 2).
        let bne_plus8 = 0x5400_0041u32;
        let bad_br = [kill_nzcv, bne_plus8, add_x17_st(MM0_OFF), stp_d_x17(0)];
        assert!(
            check(&bad_br, &bounds, &states, &[], &[], 16, false).is_err(),
            "branch target on STP D [X17] must reset x17_is_st"
        );
    }
}
