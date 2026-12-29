//! FLAGS2 (TIER3 WP-B, Config::flags2, docs/designs/x86-flags2.md): a producer's flag record
//! written late, or never.
//!
//! Under Config::fault_flags every instruction that can fault reads every flag, so the
//! producer before it stores its lazy record (FOP, FRES, FS1, FS2, plus a detour through T2
//! when the destination is an operand: up to six words) even when no instruction ever reads
//! the flags. With FLAGS2 (on top of STATEMAP, jit/statemap.rs) an ADD/SUB/CMP/AND/OR/XOR/TEST
//! of 32/64-bit registers or an immediate leaves the record unwritten ([`Pend`]): its result and
//! operands stay where the producer computed them (guest registers; FRES for CMP and TEST,
//! FS1 for the first operand of ADD and SUB, saved with one MOV), so
//! - a fault in a later instruction rebuilds the record from them: each instruction's state
//!   record says where they are (`FlagsAt::Pending`, [`Tr::f2_state`]), and statemap.rs
//!   `apply_state` sets the lazy record from the signal context;
//! - a Jcc, SETcc or CMOVcc compares them directly ([`Tr::f2_cond`]);
//! - the record is written, from them, only where something would read the lazy-flag
//!   registers ([`Tr::f2_canon`]): before an instruction that would overwrite one of them or that
//!   is not one of the few forms that keep it ([`Tr::f2_keeps`]), and on a block exit whose
//!   successor reads a flag ([`Tr::f2_exit`]);
//! - the next producer of every flag replaces it, and the record is never written.
//!
//! The record written late holds the words the producer would have written, so everything
//! after it is unchanged; written late it costs at most what it cost early.
//!
//! Precision (the construction rule of plans/tier3-function-translation.md `3.2): an
//! instruction that runs with a record pending writes none of the registers the record names
//! (loads into a register write it only once they complete; stores write no register), and
//! the producers that replace it write FS1 or FRES only in register-only forms, which cannot
//! raise; statemap.rs `check` enforces it at publish.

use super::*;
use crate::jit::statemap::{FlagsAt, Loc};

/// Where a value of a pending producer is: a host register (a guest register's, FRES or FS1),
/// an immediate (masked to the producer's size), or nowhere (LOGIC's operands, which no
/// evaluator reads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PLoc {
    R(R),
    Imm(u64),
    None,
}

/// Synthetic `Pend::kind` values (`Config::lazy_fault_flags`) that never appear in
/// `FlagState::op`, `Tr::known`, `Tr::exit_known`, or `Tr::nzcv`: disjoint from
/// `crate::flags::MATERIALIZED..=NZCV` (`0..=11`) and `translate::NZ_*` (`0x100..=0x1ff`).
pub(super) const PEND_IMUL: u64 = 0x200;
pub(super) const PEND_TEST_IMM: u64 = 0x201;
pub(super) const PEND_TEST_IMM_HI8: u64 = 0x202;

const _: () = {
    assert!(PEND_IMUL > crate::flags::NZCV);
    assert!(PEND_IMUL != super::NZ_FCMP && PEND_IMUL != super::NZ_MUL_OV);
    assert!(PEND_TEST_IMM != super::NZ_FCMP && PEND_TEST_IMM != super::NZ_MUL_OV);
    assert!(PEND_TEST_IMM_HI8 != super::NZ_FCMP && PEND_TEST_IMM_HI8 != super::NZ_MUL_OV);
    assert!(
        PEND_IMUL != PEND_TEST_IMM
            && PEND_TEST_IMM != PEND_TEST_IMM_HI8
            && PEND_IMUL != PEND_TEST_IMM_HI8
    );
};

/// A producer whose lazy-flag record is not written: the record it stands for is
/// `(flag_op(kind, size), res, src1, src2)`, each value where its location says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pend {
    /// ADD..=SBB, or one of `PEND_IMUL` / `PEND_TEST_IMM` / `PEND_TEST_IMM_HI8`.
    pub kind: u64,
    /// 1, 2, 4 or 8.
    pub size: u8,
    pub res: PLoc,
    pub src1: PLoc,
    pub src2: PLoc,
    /// The guest registers among the locations (bit per guest GPR): an instruction that
    /// writes one makes the record be written first.
    pub guests: u16,
}

impl Pend {
    /// Does the record keep a value in host register `r`?
    pub(crate) fn names(&self, r: R) -> bool {
        [self.res, self.src1, self.src2].contains(&PLoc::R(r))
    }

    /// Does the record name any of the four stored-record host registers (`FOP`, `FRES`, `FS1`,
    /// `FS2`)?
    pub(crate) fn names_flag(&self) -> bool {
        [FOP, FRES, FS1, FS2].iter().any(|&r| self.names(r))
    }

    pub(crate) fn is_imul(&self) -> bool {
        self.kind == PEND_IMUL
    }

    pub(crate) fn is_test_imm(&self) -> bool {
        matches!(self.kind, PEND_TEST_IMM | PEND_TEST_IMM_HI8)
    }

    /// The canonical `(FlagState kind, size)` left in the stored record after [`Tr::f2_emit`].
    pub(crate) fn emitted_known(&self) -> (u64, u8) {
        match self.kind {
            PEND_IMUL => (MATERIALIZED, 0),
            PEND_TEST_IMM | PEND_TEST_IMM_HI8 => (LOGIC, self.size),
            k => {
                debug_assert!(k <= SBB, "non-lazy Pend::kind {k:#x} in emitted_known");
                (k, self.size)
            }
        }
    }

    /// The state record's flags (statemap.rs: `Gp` for a guest register's host register,
    /// `Reserved` for FRES and FS1, which nothing else writes while the record is pending).
    pub(crate) fn flags_at(&self) -> FlagsAt {
        let loc = |l: PLoc| match l {
            PLoc::R(r) if r == FRES || r == FS1 || r == FS2 || r == FOP => Loc::Reserved(r as u8),
            PLoc::R(r) => Loc::Gp(r as u8),
            PLoc::Imm(v) => Loc::Imm(v),
            PLoc::None => Loc::None,
        };
        match self.kind {
            PEND_IMUL => FlagsAt::Imul {
                size: self.size,
                src1: loc(self.src1),
                src2: loc(self.src2),
            },
            PEND_TEST_IMM | PEND_TEST_IMM_HI8 => {
                let PLoc::Imm(imm) = self.src2 else {
                    unreachable!("PEND_TEST_IMM keeps its mask in src2");
                };
                FlagsAt::TestImm {
                    size: self.size,
                    shift: if self.kind == PEND_TEST_IMM_HI8 { 8 } else { 0 },
                    src: loc(self.src1),
                    imm,
                }
            }
            k => {
                debug_assert!(k <= SBB, "non-lazy Pend::kind {k:#x} in FlagsAt::Pending");
                FlagsAt::Pending {
                    kind: k as u8,
                    size: self.size,
                    res: loc(self.res),
                    src1: loc(self.src1),
                    src2: loc(self.src2),
                }
            }
        }
    }
}

/// The guest GPR an instruction writes through its first operand, as a bit (0: none).
fn dest_bit(o: &Operand) -> u16 {
    match *o {
        Operand::Gpr { num, .. } | Operand::High8(num) => 1 << num,
        _ => 0,
    }
}

impl Tr<'_> {
    /// FLAGS2 inside an x64 function unit (OPT-X64 B2.1, `Config::unit_flags2`): non-unit
    /// regions (`exit_rec`) and i386 (carrier-on) stay unchanged.
    pub(super) fn f2_unit(&self) -> bool {
        self.cfg.unit_flags2 && !self.cfg.bits32 && self.un.is_some()
    }

    /// FLAGS2 is on for this translation: the switch under Config::fault_flags with this
    /// translation's state records (`Tr::sm`: not in single steps, nor in the retry of a
    /// translation whose records broke the rule), outside non-unit regions, the interpreter-only
    /// mode, STATEMAP's test hook (its records name the stored record) and the runs that replay
    /// instructions (deferred NaN runs, screened x87 runs, x87 double runs).
    pub(super) fn f2_on(&self) -> bool {
        self.cfg.flags2_on()
            && self.cfg.fault_flags
            && self.sm
            && !self.cfg.statemap_shadow
            && !self.cfg.interp_only
            && (self.rg.is_none() || self.f2_unit())
            && self.defer.is_none()
            && self.x87_scr.is_none()
            && self.x87_f64_join.is_none()
    }

    /// The pending producer an ALU instruction `i` (ADD, OR, AND, SUB, XOR, CMP, TEST: the
    /// caller's arm) leaves when its record may stay unwritten: flags live (else nothing is
    /// written anyway), the record not elided, 32/64-bit register operands or an immediate
    /// (with Config::flagx also 8/16-bit CMP and TEST, CMP and TEST of memory, and a memory
    /// second operand, kept in FS1 and FS2 where the caller loads them). The caller emits
    /// ADD's and SUB's `mov FS1, dst` first ([`Tr::f2_prep`]) and computes
    /// CMP's and TEST's result into FRES.
    pub(super) fn f2_plan(&self, i: &Inst, live: u64) -> Option<Pend> {
        if !self.f2_on() || live == 0 || self.elide || i.lock {
            return None;
        }
        let s = i.size;
        // (Config::flagx: 8/16-bit CMP and TEST, CMP/TEST of memory, ADD/SUB/CMP from memory)
        let fx = self.cfg.flagx;
        let compare = matches!(i.op, Op::Cmp | Op::Test);
        if !(matches!(s, 4 | 8) || (fx && compare && matches!(s, 1 | 2))) {
            return None;
        }
        let [d, src, _] = i.ops;
        // `Config::lazy_fault_flags`: `TEST r/m, imm` (incl. `High8` at s == 1) leaves its result
        // unwritten (`PEND_TEST_IMM*`), recomputed in `statemap::apply_flags` on fault or in
        // `f2_emit` on a live cold edge. Stands down under `nzcv_carrier` (D5).
        if self.cfg.lazy_fault_flags
            && !self.carrier
            && i.op == Op::Test
            && let Operand::Imm(v) = src
        {
            let (kind, src1, guests) = match d {
                Operand::Gpr { num, size } if size == s => {
                    (PEND_TEST_IMM, PLoc::R(gp(num)), 1u16 << num)
                }
                Operand::High8(num) if s == 1 => (PEND_TEST_IMM_HI8, PLoc::R(gp(num)), 1u16 << num),
                Operand::Mem(_) if fx => (PEND_TEST_IMM, PLoc::R(FS1), 0),
                _ => return None,
            };
            return Some(Pend {
                kind,
                size: s,
                res: PLoc::None,
                src1,
                src2: PLoc::Imm(v as u64 & mask(s)),
                guests,
            });
        }
        let (dst, dbit, dn) = match d {
            Operand::Gpr { num, size } if size == s => (PLoc::R(gp(num)), 1u16 << num, Some(num)),
            // (the ALU arm loads the operand into FS1)
            Operand::Mem(_) if fx && compare => (PLoc::R(FS1), 0, None),
            // (Config::rmw_pend: a memory destination's result, and ADD's and SUB's loaded
            // value, saved into FRES and FS1 after the store, the instruction's last word that
            // can fault)
            Operand::Mem(_) if self.cfg.rmw_pend && !compare && matches!(s, 4 | 8) => {
                (PLoc::R(self.rmw_res()), 0, None)
            }
            _ => return None,
        };
        let (src2, sbit) = match src {
            // (ADD/SUB of a register to itself: the operand is the saved one)
            Operand::Gpr { num, size } if size == s && Some(num) == dn => (PLoc::R(FS1), 0),
            Operand::Gpr { num, size } if size == s => (PLoc::R(gp(num)), 1u16 << num),
            Operand::Imm(v) => (PLoc::Imm(v as u64 & mask(s)), 0),
            // (the ALU arm loads the operand into FS2 before anything else)
            Operand::Mem(_) if fx && dn.is_some() => (PLoc::R(FS2), 0),
            _ => return None,
        };
        let p = |kind, res, src1, src2, guests| {
            Some(Pend {
                kind,
                size: s,
                res,
                src1,
                src2,
                guests,
            })
        };
        match i.op {
            Op::Add => p(ADD, dst, PLoc::R(FS1), src2, dbit | sbit),
            Op::Sub => p(SUB, dst, PLoc::R(FS1), src2, dbit | sbit),
            Op::Cmp => {
                // `Config::lazy_fault_flags`: `CMP x, 0` keeps `res == src1 == x` (`gp` or `FS1`)
                // so the subtraction into `FRES` is skipped. Stands down under `nzcv_carrier` so
                // `subs FRES, x, #0` keeps host NZCV live (zero redundant compares at Jcc edges).
                if self.cfg.lazy_fault_flags && !self.carrier && matches!(src, Operand::Imm(0)) {
                    return p(SUB, dst, dst, PLoc::Imm(0), dbit);
                }
                let src2 = match src2 {
                    PLoc::R(FS1) => dst,
                    o => o,
                };
                p(SUB, PLoc::R(FRES), dst, src2, dbit | sbit)
            }
            Op::And | Op::Or | Op::Xor => p(LOGIC, dst, PLoc::None, PLoc::None, dbit),
            Op::Test => {
                // `Config::lazy_fault_flags`: `TEST r, r` (`d == src` GPR) keeps `res = gp(num)`
                // directly without writing `FRES`. Stands down under `nzcv_carrier` so `ands FRES`
                // keeps host NZCV live (zero redundant compares at Jcc / carrier_out edges).
                if self.cfg.lazy_fault_flags && !self.carrier && d == src && dn.is_some() {
                    return p(LOGIC, dst, PLoc::None, PLoc::None, dbit);
                }
                p(LOGIC, PLoc::R(FRES), PLoc::None, PLoc::None, 0)
            }
            _ => None,
        }
        .map(Self::rmw_pair)
    }

    /// Config::rmw_pend: where a memory destination's result goes: FRES (its loaded value in
    /// FS1), or FOP (and FS2) when the pending record before it names FRES or FS1 but neither
    /// of those, so the operation computes into them directly, no word after its store.
    fn rmw_res(&self) -> R {
        match self.f2 {
            Some(q) if (q.names(FRES) || q.names(FS1)) && !q.names(FOP) && !q.names(FS2) => FOP,
            _ => FRES,
        }
    }

    /// A record whose result is in FOP keeps its first operand in FS2 (the pair
    /// [`Tr::rmw_res`] picks).
    fn rmw_pair(mut p: Pend) -> Pend {
        if p.res == PLoc::R(FOP) && p.src1 == PLoc::R(FS1) {
            p.src1 = PLoc::R(FS2);
        }
        p
    }

    /// Config::rmw_pend: the registers of pending producer `p` (a memory destination's) free
    /// of the record before it, `prior`: the operation then loads and computes into them.
    pub(super) fn rmw_direct(p: &Pend, prior: Option<Pend>) -> bool {
        prior.is_some_and(|q| {
            [p.res, p.src1]
                .iter()
                .all(|l| !matches!(*l, PLoc::R(r) if q.names(r)))
        })
    }

    /// Config::rmw_pend: the pending producer an INC or DEC of a 32/64-bit register or memory
    /// operand leaves (its operand in FS1, its result in its register or, for memory, in FRES
    /// after the store). The caller has saved the CF it keeps in RFLAGS ([`Tr::save_cf`]).
    pub(super) fn f2_plan_incdec(&self, i: &Inst, live: u64) -> Option<Pend> {
        if !self.cfg.rmw_pend
            || !self.f2_on()
            || live == 0
            || self.elide
            || i.lock
            || !matches!(i.size, 4 | 8)
        {
            return None;
        }
        let (res, guests) = match i.ops[0] {
            Operand::Gpr { num, size } if size == i.size => (PLoc::R(gp(num)), 1u16 << num),
            Operand::Mem(_) => (PLoc::R(self.rmw_res()), 0),
            _ => return None,
        };
        Some(Self::rmw_pair(Pend {
            kind: if i.op == Op::Inc { INC } else { DEC },
            size: i.size,
            res,
            src1: PLoc::R(FS1),
            src2: PLoc::Imm(1),
            guests,
        }))
    }

    /// `Config::lazy_fault_flags`: pending `PEND_IMUL` record for 2-op / 3-op `IMUL` of size 4
    /// or 8. Uses an intra-block `mov` copy-alias when available (0 extra words), else saves the
    /// overwritten source in `FS1` (or loads a memory source into `FS2`/`FS1`). Stands down under
    /// `nzcv_carrier` (D5).
    pub(super) fn f2_plan_imul(&self, i: &Inst, live: u64) -> Option<Pend> {
        if !self.cfg.lazy_fault_flags
            || self.carrier
            || !self.f2_on()
            || live == 0
            || self.elide
            || i.lock
            || i.op != Op::Imul
            || !matches!(i.size, 4 | 8)
        {
            return None;
        }
        let s = i.size;
        let [d, src, third] = i.ops;
        let Operand::Gpr { num: dnum, size } = d else {
            return None;
        };
        if size != s {
            return None;
        }
        let (src1, src2, guests) = match third {
            Operand::None => {
                let (s1, g1) = match self.alias_of(dnum, s) {
                    Some(a) => (PLoc::R(gp(a)), 1u16 << a),
                    None => (PLoc::R(FS1), 0),
                };
                let (s2, g2) = match src {
                    Operand::Gpr { num: snum, size } if size == s && snum == dnum => (s1, 0),
                    Operand::Gpr { num: snum, size } if size == s => {
                        (PLoc::R(gp(snum)), 1u16 << snum)
                    }
                    Operand::Mem(_) if self.cfg.flagx => (PLoc::R(FS2), 0),
                    _ => return None,
                };
                (s1, s2, g1 | g2)
            }
            Operand::Imm(v) => {
                let (s1, g1) = match src {
                    Operand::Gpr { num: snum, size } if size == s && snum != dnum => {
                        (PLoc::R(gp(snum)), 1u16 << snum)
                    }
                    Operand::Gpr { size, .. } if size == s => match self.alias_of(dnum, s) {
                        Some(a) => (PLoc::R(gp(a)), 1u16 << a),
                        None => (PLoc::R(FS1), 0),
                    },
                    Operand::Mem(_) if self.cfg.flagx => (PLoc::R(FS1), 0),
                    _ => return None,
                };
                (s1, PLoc::Imm(v as u64 & mask(s)), g1)
            }
            _ => return None,
        };
        Some(Pend {
            kind: PEND_IMUL,
            size: s,
            res: PLoc::None,
            src1,
            src2,
            guests,
        })
    }

    /// `Config::lazy_fault_flags`: pending `SHL`/`SHR`/`SAR` record for an immediate shift of a
    /// 32/64-bit GPR with non-zero masked count `c`. Uses an intra-block copy-alias when available,
    /// else saves the pre-shift value into `FS1`.
    pub(super) fn f2_plan_shift(&self, i: &Inst, live: u64, c: u32) -> Option<Pend> {
        if !self.cfg.lazy_fault_flags
            || !self.f2_on()
            || live == 0
            || self.elide
            || i.lock
            || !matches!(i.size, 4 | 8)
            || c == 0
        {
            return None;
        }
        let kind = match i.op {
            Op::Shl => SHL,
            Op::Shr => SHR,
            Op::Sar => SAR,
            _ => return None,
        };
        let Operand::Gpr { num, size } = i.ops[0] else {
            return None;
        };
        if size != i.size {
            return None;
        }
        let (src1, ab) = match self.alias_of(num, i.size) {
            Some(a) => (PLoc::R(gp(a)), 1u16 << a),
            None => (PLoc::R(FS1), 0),
        };
        Some(Pend {
            kind,
            size: i.size,
            res: PLoc::R(gp(num)),
            src1,
            src2: PLoc::Imm(c as u64),
            guests: (1u16 << num) | ab,
        })
    }

    /// Before a planned producer's operation: ADD's and SUB's first operand saved in FS1 (the
    /// destination is written by the operation itself).
    pub(super) fn f2_prep(&mut self, p: &Pend, d: &Operand) {
        if p.src1 == PLoc::R(FS1)
            && let Some(rd) = Self::dst_reg(d)
        {
            let k = self.a.tag(cause::FLAGS);
            self.a.mov(p.size == 8, FS1, rd);
            self.a.untag(k);
        }
    }

    /// Can instruction `i` at `a` run with the record pending (true when none is)? The ALU
    /// forms that write every arithmetic flag (they replace it; their own access, if any,
    /// comes before they write a register), and the forms that touch neither the lazy-flag
    /// registers nor a guest register the record names, nor leave generated code: MOV, MOVZX,
    /// MOVSX, MOVSXD, LEA, NOP, PUSH and POP of registers, memory and immediates, the SSE
    /// moves and float/packed-integer arithmetic into XMM registers, and the consumers that compare the producer's values themselves (Jcc, SETcc,
    /// CMOVcc; a direct JMP, whose exit writes the record when its target reads a flag).
    pub(super) fn f2_keeps(&mut self, a: u64, k: usize, i: &Inst) -> bool {
        let Some(p) = self.f2 else {
            return true;
        };
        // (a deferred NaN run starting here replays from its start, whose state it saves)
        if super::super::probe::at(a)
            || i.lock
            || i.vex != 0
            || i.rep != Rep::None
            || self.runs.get(self.next_run).is_some_and(|r| r.k0 == k)
        {
            return false;
        }
        let plain = i.ops.iter().all(|o| {
            matches!(
                o,
                Operand::Gpr { .. }
                    | Operand::High8(_)
                    | Operand::Xmm(_)
                    | Operand::Mem(_)
                    | Operand::Imm(_)
                    | Operand::None
            )
        });
        if !plain {
            return false;
        }
        let rsp = 1u16 << reg::RSP;
        let w = match i.op {
            Op::Add | Op::Or | Op::And | Op::Sub | Op::Xor | Op::Cmp | Op::Test => return true,
            // (Config::rmw_pend: they read CF from it, then replace it; a form that leaves no
            // pending record of its own writes it in its arm, before anything that can fault,
            // which is safe only when FOP and FS2 are not the record's)
            Op::Inc | Op::Dec
                if self.cfg.rmw_pend
                    && matches!(i.size, 4 | 8)
                    && !p.names(FOP)
                    && !p.names(FS2) =>
            {
                return true;
            }
            Op::Nop => 0,
            Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd | Op::Lea | Op::Setcc | Op::Cmov => {
                dest_bit(&i.ops[0])
            }
            // (translate.rs sse: every form of these operands is translated, none calls out;
            // an aligned one's #GP stub writes the record first, Tr::finish)
            Op::MovX { .. }
            | Op::Movss
            | Op::Movsd
            | Op::MovdQ
            | Op::MovqX
            | Op::MovLo
            | Op::MovHi
                if !crate::interp::mmx::is_mmx(i) =>
            {
                dest_bit(&i.ops[0])
            }
            // SSE float and packed-integer arithmetic into an XMM register: no GPR written; a
            // helper it calls writes the record first (Tr::state_canon), an FP trap applies it
            // (statemap.rs); not in an x87 zone (closing it emits the FPCR switch)
            Op::Fp(..) | Op::Pi(..)
                if !crate::interp::mmx::is_mmx(i)
                    && matches!(i.ops[0], Operand::Xmm(_))
                    && !self.x87z =>
            {
                0
            }
            Op::Push => rsp,
            Op::Pop => rsp | dest_bit(&i.ops[0]),
            // (I386-FSCOPE, Config::fscope: an inlined CALL is its push and an inlined callee's
            // RET its pop and guard, whose miss writes the record on its own path, Tr::finish;
            // under NZCV-CARRIER the miss converts the record, which carrier_known does for
            // these kinds; a direct CALL the ordinary arm translates is its push, the record
            // written there when the callee reads a flag)
            Op::Call
                if self.cfg.fscope & crate::jit::FSCOPE_INL != 0
                    && self.inl == Inl::Call
                    && helper_ops().is_empty()
                    && !self.direct.iter().any(|(x, _)| *x == a) =>
            {
                rsp
            }
            Op::Ret
                if self.cfg.fscope & crate::jit::FSCOPE_INL != 0
                    && matches!(self.inl, Inl::Ret(_))
                    && helper_ops().is_empty()
                    && (!self.carrier
                        || (matches!(p.kind, ADD | SUB | LOGIC) && self.exit_rec.is_none())) =>
            {
                rsp
            }
            Op::Call
                if self.cfg.fscope & crate::jit::FSCOPE_CALL != 0 && self.fscope_call(a, i) =>
            {
                rsp
            }
            Op::Jcc => return !(self.cfg.x87_zone_links && self.x87z),
            Op::Jmp => {
                return !(self.cfg.x87_zone_links && self.x87z)
                    && !(self.cfg.inline_ec && self.jit.is_native(i.target));
            }
            _ => return false,
        };
        w & p.guests == 0
    }

    /// I386-FSCOPE: does the direct CALL `i` at `a` reach translate's ordinary CALL arm (a
    /// push, a ring entry and a call slot), which writes a pending record only when the callee
    /// reads a flag? Not an inlined CALL, a direct native call site, an ARM64EC callee, a
    /// single step, `call $+5` under Config::call_next, or an instruction the interpreter
    /// helper runs.
    fn fscope_call(&self, a: u64, i: &Inst) -> bool {
        i.op == Op::Call
            && self.inl == Inl::Plain
            && !self.cfg.single_step
            && helper_ops().is_empty()
            && !(self.cfg.inline_ec && self.jit.is_native(i.target))
            && !(self.cfg.call_next && i.target == a + i.len as u64)
            && !self.direct.iter().any(|(x, _)| *x == a)
    }

    /// The flags of the current instruction's state record: where the pending producer's
    /// values are (None: no record pending, tier 1's stored record).
    pub(super) fn f2_state(&self) -> Option<FlagsAt> {
        // (CARRIER_REC: the carrier form kept, carried.rs)
        if let Some(f) = self.cform_state() {
            return Some(f);
        }
        self.f2.map(|p| p.flags_at())
    }

    /// The record of `p` into FOP, FRES, FS1 and FS2: the words [`Tr::set_flags_body`] would
    /// have written at the producer (no scratch register: a fault stub can write it too).
    /// NZCV and every register but those four stay as they are.
    pub(super) fn f2_emit(&mut self, p: Pend) {
        let k = self.a.tag(cause::FLAGS);
        let (s, sf) = (p.size, p.size == 8);
        let w0 = self.a.code.len();
        if emit_pend_lazy(&mut self.a, p) {
            debug_assert!(
                self.a.code[w0..].iter().all(|&w| !nzcv_writer(w)),
                "FLAGS2: f2_emit({:#x}) wrote NZCV",
                p.kind
            );
            self.fop_stale = false;
            self.a.untag(k);
            return;
        }
        debug_assert!(
            p.kind <= SBB,
            "non-lazy Pend::kind {:#x} in f2_emit",
            p.kind
        );
        // (8/16 bits, Config::flagx: the values zero-extended, as tier 1's record holds them;
        // FRES, FS1 and FS2 already are: the ALU arm's UXT, LDRB and LDRH)
        let narrow = s < 4;
        // (Config::rmw_pend: a result in FOP, its first operand in FS2, read before written)
        let late = p.res == PLoc::R(FOP);
        if !late {
            self.a.movz(true, FOP, flag_op(p.kind, s) as u32, 0);
        }
        match p.res {
            PLoc::R(FRES) => {}
            PLoc::R(r) if s == 8 => self.a.mov(true, FRES, r),
            PLoc::R(r) => self.a.uxt(FRES, r, s),
            _ => unreachable!("a pending producer's result is in a register"),
        }
        if p.kind != LOGIC {
            match p.src1 {
                PLoc::R(FS1) => {}
                PLoc::R(r) if narrow => self.a.uxt(FS1, r, s),
                PLoc::R(r) => self.a.mov(sf, FS1, r),
                _ => unreachable!("ADD, SUB and CMP keep their first operand"),
            }
            match p.src2 {
                PLoc::R(FS2) => {}
                PLoc::R(r) if narrow => self.a.uxt(FS2, r, s),
                PLoc::R(r) => self.a.mov(sf, FS2, r),
                PLoc::Imm(v) => self.a.mov_imm(true, FS2, v),
                PLoc::None => unreachable!("ADD, SUB and CMP keep their second operand"),
            }
        }
        if late {
            self.a.movz(true, FOP, flag_op(p.kind, s) as u32, 0);
        }
        self.fop_stale = false;
        self.a.untag(k);
    }

    /// Write the pending record now (nothing when none is pending): from here on the lazy-flag
    /// registers hold it, as if the producer had written it.
    pub(super) fn f2_canon(&mut self) {
        // (CARRIER_REC: the kept carrier form's record form, carried.rs)
        if self.cform.is_some() {
            self.carrier_save();
            return;
        }
        if let Some(p) = self.f2.take() {
            self.f2_emit(p);
            self.known = Some(p.emitted_known());
            if p.is_imul() {
                self.nzcv = None;
                self.nz_cur = None;
            }
            // (Config::rmw_pend: written over FOP and FS2, which the record in force names
            // when this is inside an instruction; PEND_IMUL also overwrites FS1/FS2: state
            // canonical from here)
            if p.res == PLoc::R(FOP) || p.is_imul() {
                self.state_canon();
            }
        }
    }

    /// Dead-edge half of [`Tr::f2_exit`]: caller already proved `live_in(target, 2) == 0`
    /// (e.g. via `jcc_fall_live`/`jcc_taken_live`), so no `Jit::live_in` query is repeated.
    pub(super) fn f2_exit_dead(&mut self, p: Option<Pend>) {
        match p {
            Some(p) => self.f2_drop(p),
            None => self.fop_clear_if_dirty(),
        }
    }

    /// On a block exit to `target` (code that runs only on that path): the pending record `p`
    /// written when the target reads a flag (a fault there included), else `FOP` reset to
    /// `MATERIALIZED` if `p` names a lazy-flag register or an earlier `rmw_pend` left
    /// guest data in `FOP` (`Tr::fop_stale`).
    pub(super) fn f2_exit(&mut self, p: Option<Pend>, target: u64) {
        if let Some(p) = p
            && self.jit.live_in(target, 2) != 0
        {
            self.f2_emit(p);
            // (NZCV-CARRIER: the slot after it converts that record)
            self.exit_known = Some(p.emitted_known());
        } else {
            self.f2_exit_dead(p);
        }
    }

    /// A pending record p dropped where its flags are dead: when it names a register of the
    /// stored record (Config::rmw_pend's values over FOP, an operand saved in FS1, one loaded
    /// into FS2), that record is torn (an older kind in FOP over p's values), so FOP gets
    /// MATERIALIZED and the record is CpuState::rflags, an earlier producer's flags. Also clears
    /// stale guest data left in `FOP` by an earlier `rmw_pend` (`Tr::fop_stale`). The
    /// code after it writes every flag first, but a suspend at its entry's safe point, and the run
    /// loop at that entry (FlagState::to_nzcv), read the record.
    pub(super) fn f2_drop(&mut self, p: Pend) {
        if [FOP, FRES, FS1, FS2].iter().any(|&r| p.names(r)) {
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
        } else {
            self.fop_clear_if_dirty();
        }
    }

    /// Maintains the invariant `Torn(FOP..FS2) => self.f2.is_some_and(Pend::names_flag)`.
    /// Whenever an instruction replaces `prior` without writing `FOP` and leaves `next` as
    /// `None` or a GPR-only `Pend` (`!next.names_flag()`), emit `f2_drop(prior)` after the
    /// instruction's last raising word.
    pub(super) fn f2_replace_drop(&mut self, prior: Option<Pend>, next: Option<Pend>) {
        if self.cfg.fault_flags && self.may_tear() {
            // Under `fault_flags` + `may_tear()`, cold dead-exit handling resets any torn
            // `FRES`/`FS1`/`FS2` record at every dead observer with zero hot words, and
            // `Tr::fop_stale` tracks stale guest data in `FOP` through to
            // `fop_clear_if_dirty()` / `f2_exit_dead()` at exits and `state_canon`.
            return;
        }
        if let Some(q) = prior
            && !next.is_some_and(|p| p.names_flag())
        {
            self.f2_drop(q);
        }
    }

    /// A block-ending branch to `a` or `b`: when both read a flag, the pending record written
    /// here, once for both (None returned); else the pending record, for [`Tr::f2_exit`] on
    /// the edge that reads it.
    pub(super) fn f2_split(&mut self, a: u64, b: u64) -> Option<Pend> {
        self.f2?;
        if self.jit.live_in(a, 2) != 0 && self.jit.live_in(b, 2) != 0 {
            debug_assert!(
                !self.f2.is_some_and(|p| p.is_imul()),
                "FLAGS2: PEND_IMUL reached f2_split both-live after cond()"
            );
            self.f2_canon();
        }
        self.f2.take()
    }

    /// Do the words from `at` on leave host NZCV as the pending producer's flag-setting form
    /// left it? None of them writes NZCV or calls out, and every branch among them is a link
    /// slot's (an exit: the path that goes on is the one that did not take it) or goes forward
    /// within them (no word outside these runs between). Conservative: any word that could set
    /// flags (system instructions included) or branch elsewhere says no.
    pub(super) fn f2_nz_holds(&self, at: usize) -> bool {
        let code = &self.a.code;
        (at..code.len()).all(|k| {
            let w = code[k];
            let fwd = |off: i64| off > 0 && k as i64 + off <= code.len() as i64;
            let sext = |v: u32, bits: u32| ((v << (32 - bits)) as i32 >> (32 - bits)) as i64;
            if nzcv_writer(w) {
                return false;
            }
            if w >> 26 == 0b000101 {
                // B: a link slot's, or forward within
                return self.slots.iter().any(|s| s.0 == 4 * k) || fwd(sext(w & 0x3ff_ffff, 26));
            }
            if w & 0xff00_0010 == 0x5400_0000 || (w >> 25) & 0x3f == 0b011010 {
                // B.cond, CBZ/CBNZ: forward within
                return fwd(sext((w >> 5) & 0x7_ffff, 19));
            }
            if (w >> 25) & 0x3f == 0b011011 {
                // TBZ/TBNZ
                return fwd(sext((w >> 5) & 0x3fff, 14));
            }
            // BR, BLR, RET and their kin
            w >> 25 != 0b110_1011
        })
    }

    /// x86 condition base `b` (cc >> 1) from the pending producer's values: NZCV set so that
    /// the returned condition holds iff it does, as [`Tr::cond_body`] does from FS1/FS2 for a
    /// known producer. None (nothing emitted) for the conditions that path does not cover
    /// (parity; CF|ZF after ADD).
    pub(super) fn f2_cond(&mut self, b: u8) -> Option<Cond> {
        let p = self.f2?;
        // Dispatch PEND_IMUL and PEND_TEST_IMM* BEFORE `if p.size < 4`.
        if p.is_imul() {
            if b == 0 && self.f2_nz.is_some_and(|at| self.f2_nz_holds(at)) {
                return Some(Cond::Ne);
            }
            return None;
        }
        if p.is_test_imm() {
            let (PLoc::R(src), PLoc::Imm(imm)) = (p.src1, p.src2) else {
                return None;
            };
            let hi8 = p.kind == PEND_TEST_IMM_HI8;
            if b == 2 {
                if !hi8 && self.a.tst_imm(p.size == 8, src, imm) {
                    return Some(Cond::Eq);
                }
                if hi8 && self.a.tst_imm(false, src, imm << 8) {
                    return Some(Cond::Eq);
                }
            } else if b == 4 && p.size >= 4 && !hi8 && self.a.tst_imm(p.size == 8, src, imm) {
                return Some(Cond::Mi);
            }
            return None;
        }
        // (8/16 bits, Config::flagx: the values shifted to the top, as the ALU arm's own
        // compare does; registers may hold more than the operand above it)
        if p.size < 4 {
            let sh = 64 - 8 * p.size as u32;
            let PLoc::R(res) = p.res else {
                return None;
            };
            if b == 5 || p.kind == ADD {
                return None;
            }
            // ZF from the result (zero-extended by the ALU arm when in FRES/FS1; guest GPRs may
            // hold non-zero upper bytes, so mask with `tst_imm`); CF and ZF of a compare with
            // the second operand zero-extended in the compare itself (the first one is when it
            // was loaded into FS1)
            if b == 2 {
                if res == FRES || res == FS1 {
                    self.a.cmp_imm(false, res, 0);
                } else {
                    let ok = self.a.tst_imm(false, res, mask(p.size));
                    debug_assert!(ok);
                }
                return sub_map(b);
            }
            if p.kind == SUB
                && matches!(b, 1 | 3)
                && let PLoc::R(a) = p.src1
            {
                let a = if a == FS1 {
                    a
                } else {
                    self.a.uxt(X16, a, p.size);
                    X16
                };
                match p.src2 {
                    PLoc::R(r) => self.a.cmp_uxt(a, r, p.size),
                    PLoc::Imm(v) if v < 4096 => self.a.cmp_imm(false, a, v as u32),
                    PLoc::Imm(v) => {
                        self.a.mov_imm(true, X17, v);
                        self.a.cmp(false, a, X17);
                    }
                    PLoc::None => return None,
                }
                return sub_map(b);
            }
            if b == 4 || p.kind == LOGIC {
                self.a.lsl_imm(true, X16, res, sh);
                self.a.cmp_imm(true, X16, 0);
                return sub_map(b);
            }
            let PLoc::R(a) = p.src1 else {
                return None;
            };
            self.a.lsl_imm(true, X16, a, sh);
            match p.src2 {
                PLoc::R(r) => self.a.lsl_imm(true, X17, r, sh),
                PLoc::Imm(v) => self.a.mov_imm(true, X17, v << sh),
                PLoc::None => return None,
            }
            self.a.cmp(true, X16, X17);
            return sub_map(b);
        }
        // (host NZCV still the producer's: nothing to compute)
        if let Some(at) = self.f2_nz
            && self.f2_nz_holds(at)
            && let Some(c) = nz_map(p.kind, b)
        {
            return Some(c);
        }
        let sf = p.size == 8;
        let uses_cf = matches!(b, 1 | 3);
        // (INC and DEC: CF is RFLAGS's, read through the written record)
        if b == 5
            || (p.kind == ADD && uses_cf && b != 1)
            || (matches!(p.kind, INC | DEC) && uses_cf)
        {
            return None;
        }
        let PLoc::R(res) = p.res else {
            return None;
        };
        // ZF and SF from the result (any kind), LOGIC's every flag (CF = OF = 0: a compare
        // with zero leaves C set and V clear, as Tr::cmp_res0 for a known LOGIC producer)
        if b == 2 || b == 4 || p.kind == LOGIC {
            self.a.cmp_imm(sf, res, 0);
            return sub_map(b);
        }
        if matches!(p.kind, SHL | SHR | SAR) {
            return None;
        }
        let PLoc::R(a) = p.src1 else {
            return None;
        };
        // (INC and DEC compare as ADD and SUB of their immediate 1: N, Z and V are theirs)
        let kind = match p.kind {
            INC => ADD,
            DEC => SUB,
            k => k,
        };
        match (p.src2, kind) {
            (PLoc::R(r), SUB) => self.a.cmp(sf, a, r),
            (PLoc::R(r), _) => self.a.cmn(sf, a, r),
            (PLoc::Imm(v), SUB) if v < 4096 => self.a.cmp_imm(sf, a, v as u32),
            (PLoc::Imm(v), _) if v < 4096 => self.a.adds_imm(sf, ZR, a, v as u32),
            (PLoc::Imm(v), kind) => {
                self.a.mov_imm(true, X17, v);
                if kind == SUB {
                    self.a.cmp(sf, a, X17);
                } else {
                    self.a.cmn(sf, a, X17);
                }
            }
            (PLoc::None, _) => return None,
        }
        if p.kind == ADD && b == 1 {
            Some(Cond::Hs)
        } else {
            sub_map(b)
        }
    }
}

/// Emit the S-2 synthetic lazy records (`PEND_TEST_IMM*` / `PEND_IMUL`) into `{FOP, FRES, FS1,
/// FS2}` (plus `[ST, #off::RFLAGS]` for `PEND_IMUL`), touching no other register and **never
/// writing NZCV** (enforced by `debug_assert!` in [`Tr::f2_emit`] and unit tests below).
/// Returns `true` when `p` was handled; generic ALU kinds (`ADD..=SBB`) return `false` and stay
/// in [`Tr::f2_emit`].
fn emit_pend_lazy(a: &mut Asm, p: Pend) -> bool {
    let (s, sf) = (p.size, p.size == 8);
    if p.is_test_imm() {
        // Strictly {FOP, FRES} (0 scratch regs; NZCV untouched).
        let (PLoc::R(src), PLoc::Imm(imm)) = (p.src1, p.src2) else {
            unreachable!("PEND_TEST_IMM keeps src in src1 and mask in src2");
        };
        if p.kind == PEND_TEST_IMM_HI8 {
            a.ubfx(false, FRES, src, 8, 8);
            if !a.and_imm(false, FRES, FRES, imm) {
                a.mov_imm(false, FOP, imm);
                a.and(false, FRES, FRES, FOP);
            }
        } else if !a.and_imm(sf, FRES, src, imm) {
            a.mov_imm(sf, FOP, imm);
            a.and(sf, FRES, src, FOP);
        }
        a.movz(true, FOP, flag_op(LOGIC, s) as u32, 0);
        return true;
    }
    if p.is_imul() {
        // Strictly {FOP, FRES, FS1, FS2} (0 scratch regs: X16 live at inl_miss, T0 live at
        // f2_faults) and strictly NZCV-free: recomputes `FlagState::set_imul`
        // into `CpuState::rflags` and sets `FOP = MATERIALIZED`.
        let PLoc::R(r1) = p.src1 else {
            unreachable!("PEND_IMUL keeps src1 in a register");
        };
        let r2 = match p.src2 {
            PLoc::R(r) => r,
            PLoc::Imm(v) => {
                a.mov_imm(sf, FS2, v);
                FS2
            }
            PLoc::None => unreachable!("PEND_IMUL keeps src2 in a register or immediate"),
        };
        // Product into FRES (`lo` in low `s` bytes) and overflow diff into FS1 (0 iff fits).
        if s == 4 {
            a.smull(FRES, r1, r2);
            a.sxt(FS1, FRES, 4);
            a.eor(true, FS1, FS1, FRES);
        } else {
            a.mul(true, FRES, r1, r2);
            a.smulh(FOP, r1, r2);
            a.asr_imm(true, FS1, FRES, 63);
            a.eor(true, FS1, FOP, FS1);
        }
        // OF = CF = (FS1 != 0): clz(64-bit) == 64 iff zero, else 0..=63; >> 6 gives !ov; ^ 1 gives ov.
        a.clz(true, FS1, FS1);
        a.lsr_imm(true, FS1, FS1, 6);
        let ok = a.eor_imm(false, FS1, FS1, 1);
        debug_assert!(ok);
        a.orr_lsl(true, FS2, FS1, FS1, 11);
        // ZF = (lo == 0): clz(sf) == 32/64 iff lo == 0; >> (5/6) gives 1 iff zero.
        a.clz(sf, FS1, FRES);
        a.lsr_imm(sf, FS1, FS1, if sf { 6 } else { 5 });
        a.orr_lsl(true, FS2, FS2, FS1, 6);
        // SF = top bit of lo (bit 31 or 63).
        a.lsr_imm(sf, FS1, FRES, if sf { 63 } else { 31 });
        a.orr_lsl(true, FS2, FS2, FS1, 7);
        // PF = even parity of low byte of lo (AF = 0).
        a.and_imm(false, FS1, FRES, 0xff);
        a.eor_lsr(false, FS1, FS1, FS1, 4);
        a.eor_lsr(false, FS1, FS1, FS1, 2);
        a.eor_lsr(false, FS1, FS1, FS1, 1);
        a.and_imm(false, FS1, FS1, 1);
        a.eor_imm(false, FS1, FS1, 1);
        a.orr_lsl(true, FS2, FS2, FS1, 2);
        a.ldr_uoff(8, FOP, ST, off::RFLAGS);
        a.mov_imm(
            true,
            FS1,
            fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF,
        );
        a.bic(true, FOP, FOP, FS1);
        a.orr(true, FOP, FOP, FS2);
        a.str_uoff(8, FOP, ST, off::RFLAGS);
        a.movz(true, FOP, MATERIALIZED as u32, 0);
        return true;
    }
    false
}

/// Can AArch64 word `w` write NZCV (or call code that may)? Conservative: the flag-setting
/// data-processing forms (ADDS/SUBS/ANDS/BICS, ADCS/SBCS, CCMP/CCMN, RMIF/SETF), FCMP/FCCMP,
/// every system instruction (MSR NZCV, CFINV, AXFLAG ...) and BL.
pub(crate) fn nzcv_writer(w: u32) -> bool {
    let s = w & (1 << 29) != 0;
    ((w >> 23) & 0x3f == 0b10_0010 && s)
        || ((w >> 23) & 0x3f == 0b10_0100 && (w >> 29) & 3 == 3)
        || ((w >> 24) & 0x1f == 0b0_1010 && (w >> 29) & 3 == 3)
        || ((w >> 24) & 0x1f == 0b0_1011 && s)
        || ((w >> 21) & 0xff == 0b1101_0000 && s)
        || (w >> 21) & 0xff == 0b1101_0010
        || (w >> 24 == 0x1e
            && w & (1 << 21) != 0
            && ((w >> 10) & 0xf == 0b1000 || (w >> 10) & 3 == 1))
        || w >> 22 == 0b11_0101_0100
        || w >> 26 == 0b10_0101
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Contract test: NO S-2 lazy `emit_pend_lazy` (`PEND_IMUL`, `PEND_TEST_IMM`,
    /// `PEND_TEST_IMM_HI8`) sequence may emit a flag-setting AArch64 word (`nzcv_writer`).
    /// Generic ALU kinds (`ADD..=SBB`, including `SHL`/`SHR`/`SAR`) stay inline in [`Tr::f2_emit`]
    /// and emit only `movz`/`mov`/`uxt`/`mov_imm` (never flag-setting).
    #[test]
    fn f2_emit_never_writes_nzcv_for_any_pend_kind() {
        // Sanity check that `nzcv_writer` itself detects flag-setting instructions (non-vacuous).
        let mut probe = Asm::new();
        probe.cmp(true, FS1, FRES);
        probe.cmp_imm(false, FRES, 0);
        probe.cmn(true, FS1, FS2);
        probe.adds_imm(true, FS1, FS1, 1);
        probe.subs_imm(false, FS1, FS1, 1);
        probe.ands(true, ZR, FS1, FS2);
        assert!(probe.tst_imm(false, FRES, 0xff));
        for (i, &w) in probe.code.iter().enumerate() {
            assert!(
                nzcv_writer(w),
                "nzcv_writer failed to classify flag-setting probe word #{i} ({w:#010x})"
            );
        }

        let cases: &[(&str, Pend, Option<usize>)] = &[
            (
                "imul32_gpr_gpr",
                Pend {
                    kind: PEND_IMUL,
                    size: 4,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::R(gp(1)),
                    guests: 0b11,
                },
                Some(25),
            ),
            (
                "imul32_fs1_fs2",
                Pend {
                    kind: PEND_IMUL,
                    size: 4,
                    res: PLoc::None,
                    src1: PLoc::R(FS1),
                    src2: PLoc::R(FS2),
                    guests: 0,
                },
                Some(25),
            ),
            (
                "imul32_gpr_imm16",
                Pend {
                    kind: PEND_IMUL,
                    size: 4,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(12345),
                    guests: 1,
                },
                Some(26),
            ),
            (
                "imul32_fs1_imm32",
                Pend {
                    kind: PEND_IMUL,
                    size: 4,
                    res: PLoc::None,
                    src1: PLoc::R(FS1),
                    src2: PLoc::Imm(0x1234_5678),
                    guests: 0,
                },
                Some(27),
            ),
            (
                "imul64_gpr_gpr",
                Pend {
                    kind: PEND_IMUL,
                    size: 8,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::R(gp(1)),
                    guests: 0b11,
                },
                Some(26),
            ),
            (
                "imul64_fs1_fs2",
                Pend {
                    kind: PEND_IMUL,
                    size: 8,
                    res: PLoc::None,
                    src1: PLoc::R(FS1),
                    src2: PLoc::R(FS2),
                    guests: 0,
                },
                Some(26),
            ),
            (
                "imul64_gpr_imm64",
                Pend {
                    kind: PEND_IMUL,
                    size: 8,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(0x1234_5678_9abc_def0),
                    guests: 1,
                },
                Some(30),
            ),
            (
                "test_imm8_enc",
                Pend {
                    kind: PEND_TEST_IMM,
                    size: 1,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(0x01),
                    guests: 1,
                },
                None,
            ),
            (
                "test_imm8_nonenc",
                Pend {
                    kind: PEND_TEST_IMM,
                    size: 1,
                    res: PLoc::None,
                    src1: PLoc::R(FS1),
                    src2: PLoc::Imm(0x55),
                    guests: 0,
                },
                None,
            ),
            (
                "test_imm64_nonenc",
                Pend {
                    kind: PEND_TEST_IMM,
                    size: 8,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(0x1234_5678_9abc_def0),
                    guests: 1,
                },
                None,
            ),
            (
                "test_imm_hi8_enc",
                Pend {
                    kind: PEND_TEST_IMM_HI8,
                    size: 1,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(0x01),
                    guests: 1,
                },
                None,
            ),
            (
                "test_imm_hi8_nonenc",
                Pend {
                    kind: PEND_TEST_IMM_HI8,
                    size: 1,
                    res: PLoc::None,
                    src1: PLoc::R(gp(0)),
                    src2: PLoc::Imm(0x55),
                    guests: 1,
                },
                None,
            ),
        ];

        for &(name, pend, want_len) in cases {
            let mut a = Asm::new();
            assert!(
                emit_pend_lazy(&mut a, pend),
                "{name}: expected emit_pend_lazy to handle kind {:#x}",
                pend.kind
            );
            for (idx, &w) in a.code.iter().enumerate() {
                assert!(
                    !nzcv_writer(w),
                    "{name}: emitted NZCV-writing word #{idx} ({w:#010x}) in emit_pend_lazy"
                );
            }
            if let Some(n) = want_len {
                assert_eq!(
                    a.code.len(),
                    n,
                    "{name}: expected {n} words, got {} ({:#010x?})",
                    a.code.len(),
                    a.code
                );
            }
        }

        // Generic ALU kinds stay in `Tr::f2_emit` (movz/mov/uxt/mov_imm only): `emit_pend_lazy`
        // must return `false` and emit nothing for them.
        for kind in [ADD, SUB, LOGIC, INC, DEC, SHL, SHR, SAR] {
            let mut a = Asm::new();
            let p = Pend {
                kind,
                size: 4,
                res: PLoc::R(gp(0)),
                src1: PLoc::R(FS1),
                src2: PLoc::Imm(1),
                guests: 1,
            };
            assert!(
                !emit_pend_lazy(&mut a, p),
                "generic ALU kind {kind:#x} must fall through to Tr::f2_emit"
            );
            assert!(a.code.is_empty());
        }
    }
}
