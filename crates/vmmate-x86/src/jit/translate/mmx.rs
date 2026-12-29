//! Native MMX.
//!
//! MMn lives in `X87::exact_m[n]` while the x87 unit is in MMX state (crate::x87's "MMX
//! aliasing": TOP = 0, all tags valid, every register's 80-bit value kept exactly). The first
//! MMX instruction of a run checks that state with two loads; outside it the instruction runs
//! through the interpreter helper, which enters MMX state, so the rest of the run needs no
//! check. A run ends at any instruction that may change the x87 state or leave generated code
//! in the middle of a block ([`ends_run`]). A write stores the value, the sign/exponent (all
//! ones; once per register and run) and the register's double (crate::x87::mmx_double), so
//! FSAVE/FXSAVE/CONTEXT images and x87 code see what the interpreter leaves.
//!
//! XPERF-MMXLAZY (`Config::mmx_lazy`): a write stores the value only; a run sets
//! `X87::st_stale` once (one STRB: at its entry check, on the native and the helper path alike,
//! else beside its first sign/exponent store), and the readers of the doubles recompute them
//! (crate::x87 "MMX aliasing"). A 4x4 MMX transform block (45 instructions) went from 721 host
//! words to 228, 16 to 5 per instruction (measured on such a block; see `tests/mmx.rs`
//! `lazy_doubles_shrink_mmx_butterfly`).
//!
//! Translated: MOVD/MOVQ in every direction, MOVQ2DQ/MOVDQ2Q, MOVNTQ, the logic ops,
//! PADDQ/PSUBQ, PMULUDQ, the lane-wise arithmetic NEON has (add/sub with and without
//! saturation, compares, PMULLW, min/max, PAVGB/W), unpacks, packs, shifts by an immediate
//! and PSLLQ/PSRLQ by a register, PSHUFW, PINSRW/PEXTRW, PMOVMSKB, PSHUFB, EMMS, CVTPI2PS
//! (from MMn or m64) and CVTPS2PI/CVTTPS2PI; with `Config::avxq`'s AVXQ_FORMS also PSADBW,
//! PMULHW/PMULHUW, PMADDWD and the SSSE3 group (PABS*, PSIGN*, PMADDUBSW, PMULHRSW, PHADD*,
//! PHSUB*, PALIGNR). The rest (word/dword shifts by a register, CVTPI2PD/CVTPD2PI, MASKMOVQ,
//! and the forms above without the lever) runs in the interpreter helper.
//!
//! OPT-X64 MMXV (`Config::mmxv`): within a run, MMn's copies stay in the pool
//! registers v24..v31 beside the YMM upper halves' (translate/avx.rs `YCache::mm`, LRU, nothing
//! pinned across instructions). A read of a held copy loads nothing ([`Tr::mmv`]); a write stores
//! the result register to `exact_m` (written through, so the state is exact after every
//! instruction: faults, helpers, FSAVE/FXSAVE, CONTEXT and x87 code see what they did) and keeps
//! it as the copy ([`Tr::mmv_put`]); MOVQ mm, mm shares the source's register. A copy's upper
//! 64 bits are unspecified: every form reads its low lanes only, CVTPI2PS and MOVQ2DQ clear them
//! first. The copies go wherever the YMM ones go (Tr::one: helpers, calls out, every instruction
//! outside the keeping forms, which MMX forms join under the switch), at x87 zone switches, in
//! `Tr::escape` and before deferred runs.

use super::*;
use crate::decode::CvtPi;
use crate::x87::x87off;

const MM: u32 = off::X87 + x87off::EXACT_M;
const SE: u32 = off::X87 + x87off::EXACT_SE;
const STD: u32 = off::X87 + x87off::ST;
const STALE: u32 = off::X87 + x87off::ST_STALE;
const _: () = assert!(STALE < 4096);
/// `Tr::mmx_se`'s bit for "this run has set `X87::st_stale`" (`Config::mmx_lazy`).
pub(super) const STALE_SET: u16 = 1 << 8;
/// OPT-X64 MMXV (`Config::mmxv`): MMX register reads that found their copy in a pool register,
/// and those that loaded one (translation time, the blocks' own passes).
pub static MMXV_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static MMXV_LOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// OPT-X64 MMXWB (`Config::mmxwb`): MMX writes left unstored in their copies, and the stores
/// that wrote unstored values to the state later (translation time).
pub static MMXWB_DEFERRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static MMXWB_STORES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// MMX values in GPRs: the destination's / result, the source.
const MA: R = T0;
const MB: R = T1;

/// Whether `i` may change the x87 state or leave generated code before the block ends (so an
/// MMX run, see the module doc, cannot continue past it).
pub(super) fn ends_run(i: &Inst) -> bool {
    matches!(
        i.op,
        Op::X87(_)
            | Op::Fninit
            | Op::Fnclex
            | Op::Fldcw
            | Op::Fnstcw
            | Op::Fnstsw
            | Op::Fxsave
            | Op::Fxrstor
            | Op::Xsave(_)
            | Op::Xrstor
            | Op::Emms
            | Op::Call
            | Op::CallInd
            | Op::Ret
            | Op::Retf
            | Op::FarJmp
            | Op::FarCall
            | Op::Int
            | Op::Int3
            | Op::Syscall
            | Op::Hlt
            | Op::Icebp
            | Op::Ud2
            | Op::LoadSeg
    )
}

fn mm(n: u8) -> u32 {
    MM + 8 * (n as u32 & 7)
}

/// MMn's offset in the state (`X87::exact_m[n]`).
pub(super) fn mm_off(n: u8) -> u32 {
    mm(n)
}

/// MMn's sign/exponent's offset in the state (`X87::exact_se[n]`). (`Tr::mflush`'s merged
/// stores of four and two marks need it 8-byte aligned.)
const _: () = assert!(SE.is_multiple_of(8));
pub(super) fn se_off(n: u8) -> u32 {
    SE + 2 * (n as u32 & 7)
}

/// OPT-X64 MMXWARM (`Config::mmx_warm`): may a self-loop block's back edge skip its
/// first instruction's MMX run prologue? Only when that instruction is a native MMX form that
/// begins a run (the prologue's code is its) and nothing in the block ends the run or empties
/// the tags (`ends_run`, EMMS): then every iteration that reaches the back edge left x87 in MMX
/// state, its tags valid and (`Config::mmx_lazy`) its st_stale mark set.
pub(super) fn warm_loop_ok(insts: &[(u64, Inst, bool)], forms: bool) -> bool {
    let Some((_, i0, _)) = insts.first() else {
        return false;
    };
    crate::interp::mmx::is_mmx(i0)
        && i0.op != Op::Emms
        && !matches!(i0.op, Op::Cvtpi(_))
        && crate::interp::mmx::enters_mmx_state(i0)
        && Tr::mmx_fast(i0, forms)
        && !insts
            .iter()
            .any(|(_, i, _)| ends_run(i) || i.op == Op::Emms)
}

/// `Config::mmxr`: may `i`'s code raise (a memory operand, an implicit stack access)? Only
/// those protect the registers of the unstored values.
pub(super) fn mmxr_raises(i: &Inst) -> bool {
    matches!(i.op, Op::Push | Op::Pop) || i.ops.iter().any(|o| matches!(o, Operand::Mem(_)))
}

/// `Config::mmxr`: at most this many pool registers keep unstored MMX values across a form
/// that can raise.
pub(super) const MMXR_PROTECT_MAX: u32 = 4;
pub(super) const MMXR_PROTECT_MAX_VRA: u32 = 8;

/// `Config::mmxr`: instructions that began with MMX values only in their pool registers and
/// can raise; translations made again without MMXR.
pub static MMXR_KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static MMXR_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `Config::mmx_warm`: back edges branched to a warm loop head.
pub static MMX_WARM_HEADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::mmx_loop`: warm loop heads placed assuming MMX copies in the pool registers.
pub static MMX_LOOP_HEADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `Config::mmx_loop`: `Config::loop_steady` copies whose head assumes MMX copies there.
pub static MMX_STEADY_HEADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Tr<'_> {
    /// `Config::mmx_warm`: after the block's first instruction's MMX run prologue (its fast
    /// path), the warm loop head: a suspend check the cold entry branches over (it passed the
    /// entry's), which every back edge passes instead of the entry's.
    fn warm_place(&mut self, addr: u64) {
        // (Config::loop_steady: a block placed for a steady copy loops through the copy, which
        // owns its back edge and the run's MMX state; a warm head serves the MMX self-loops it
        // refuses or drops)
        if !self.mmx_warm_ok
            || self.steady
            || addr != self.start
            || self.warm_head.is_some()
            || !self.ymain
            || self.defer.is_some()
            || self.x87_scr.is_some()
            || !self.runs.is_empty()
            || self.yc_head.is_some()
        {
            return;
        }
        // (Config::mmx_loop: the copies the head assumes, loaded on the cold path; only after
        // an MMXR run entry, whose helper path rejoins through a stub that loads the pool's
        // copies, these included)
        self.mm_ok = self.cfg.mmx_loop && self.mmxr_body.is_some() && self.yc.is_empty();
        if let Some(h) = self.mm_head
            && self.mm_ok
        {
            #[cfg(debug_assertions)]
            let s0 = self.a.pos();
            self.pool_reload(&h);
            #[cfg(debug_assertions)]
            if self.cfg.vra {
                let allowed = h.live_phys_mask();
                for (wi, &w) in self.a.code.iter().enumerate().skip(s0 / 4) {
                    let hit = super::super::statemap::effects(w).v & !allowed;
                    assert_eq!(
                        hit, 0,
                        "VRA debug guard: warm_place pool_reload word {wi} ({w:#010x}) wrote \
                         {hit:#010x} outside h live mask {allowed:#010x}"
                    );
                }
            }
            self.yc = h;
            self.warm_mm = Some(h);
            if counted() {
                MMX_LOOP_HEADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let over = self.a.bcond_fwd(Cond::Al);
        let head = self.a.pos();
        self.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
        let p = self.a.cbz_fwd(false, true, X16);
        let here = self.a.pos();
        self.a.fix_bcond(over, here);
        self.warm_head = Some((head, p));
        if self.head_lazy_back {
            self.clear_lazy_head_flags();
        } else {
            self.nzcv_live_from = None;
        }
    }

    /// A back edge to the block's entry branches to the warm head ([`Tr::warm_target`]), past
    /// the entry's NZCV-CARRIER save: it saves the carrier's record form too.
    pub(super) fn warm_back(&self) -> bool {
        self.warm_head.is_some() && self.mmx_run
    }

    /// Where a back edge to the block's entry branches without a YCache loop head: the warm
    /// head (`Config::mmx_warm`) while the run is still the prologue's, else the entry.
    pub(super) fn warm_target(&mut self) -> usize {
        match self.warm_head {
            Some((head, _)) if self.mmx_run => {
                if counted() {
                    MMX_WARM_HEADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                // (Config::mmx_loop: the copies held here, and those the head assumes put in
                // their registers)
                if self.mm_ok {
                    // (a helper call in this instruction's condition clobbered the pool, as
                    // in Tr::loop_back_to)
                    let p0 = self
                        .bounds
                        .get(self.insn_bound)
                        .map_or(0, |b| b.0 as usize / 4);
                    if avx::calls_out(&self.a.code, &self.relocs, p0) {
                        self.yc.forget();
                    }
                    if self.yc.has_dirty() || self.yc.has_mm_dirty() {
                        self.yflush();
                    }
                    self.mm_back = Some(self.yc);
                    if let Some(h) = self.warm_mm {
                        self.mm_reconcile(&h);
                    }
                }
                head
            }
            _ => 0,
        }
    }

    /// Translate MMX instruction `i` (crate::interp::mmx::is_mmx): native code, or the
    /// interpreter helper for the forms without it.
    pub(super) fn mmx(&mut self, addr: u64, i: &Inst) {
        if i.op == Op::Emms {
            self.a.str_uoff(4, ZR, ST, off::X87 + x87off::TAGS);
            self.mmx_run = false;
            self.mmx_se = 0;
            return;
        }
        if let (Op::Cvtpi(CvtPi::Pi2Ps), Operand::Xmm(x), Operand::Mem(m)) =
            (i.op, i.ops[0], i.ops[1])
        {
            // CVTPI2PS xmm, m64 touches no x87 state: as the MMn form below
            self.vld(8, VB, &m, false, addr);
            self.a.scvtf_4s(VB, VB);
            self.a.ins(8, x as V, 0, VB, 0);
            return;
        }
        if !crate::interp::mmx::enters_mmx_state(i)
            || !Self::mmx_fast(i, self.cfg.avxq & AVXQ_FORMS != 0)
        {
            // the helper enters MMX state (CVTPI2PS/PD from memory touch nothing; the
            // run's state is unchanged by them either way)
            self.helper_inst(addr, i);
            if crate::interp::mmx::enters_mmx_state(i) {
                self.mmx_run = true;
            }
            return;
        }
        let mut done = None;
        if !self.mmx_run {
            if self.cfg.mmx_lazy {
                // (on both of the paths below: the helper's leaves the run's later native
                // writes without a store of their own)
                self.a.movz(false, X17, 0xff, 0);
                self.a.str_uoff(1, X17, ST, STALE);
                self.mmx_se |= STALE_SET;
            }
            // MMX state but for the tags (after EMMS: every MMX function's end): TOP 0 and
            // exact_mask & 0xffff == 0xff; then the tags are all set valid here
            self.a.ldr_uoff(4, X16, ST, off::X87 + x87off::TOP);
            self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
            self.a.and_imm(false, X17, X17, 0xffff);
            self.a
                .eor_imm(false, X17, X17, crate::x87::MMX_EXACT as u64);
            self.a.orr(true, X16, X16, X17);
            let stale = self.fop_stale;
            let fast = self.a.cbz_fwd(true, false, X16);
            // (Config::mmxr: the helper's path rejoins after the body through a stub that puts
            // the body's copies in their registers, so the body keeps the pool's copies and may
            // leave its write unstored; a run's entry has no unstored value)
            let snap = self.mmxr_on().then_some(self.yc);
            self.helper_inst(addr, i);
            done = Some(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            if let Some(s) = snap {
                debug_assert!(!s.has_dirty() && !s.has_mm_dirty());
                self.yc = s;
                self.mmxr_body = Some((here, self.faults.len()));
            }
            self.a.fix_bcond(fast, here);
            self.fop_stale = stale;
            self.a.movz(false, X16, 0xff, 0);
            self.a.str_uoff(4, X16, ST, off::X87 + x87off::TAGS);
            self.mmx_run = true;
            self.warm_place(addr);
            #[cfg(debug_assertions)]
            {
                self.vra_guard_start = Some((self.a.pos(), self.yc.live_phys_mask()));
            }
        }
        if self.mmxv() || self.cfg.vra {
            self.yc.begin();
        }
        if !(self.mmxv() && self.mmxv_body(addr, i)) && !self.mmx_body(addr, i) {
            // (a form mmx_fast admits but mmx_body has no code for: none today)
            debug_assert!(false, "mmx_body: no translation for {i:?}");
            self.helper_inst(addr, i);
        }
        if let Some(p) = done {
            let here = self.a.pos();
            if self.mmxr_on() {
                self.pool_reloads
                    .push((p, self.yc, here, addr + i.len as u64));
            } else {
                self.a.fix_bcond(p, here);
            }
        }
    }

    /// `Config::mmxr`: does `i` begin an MMX run with its prologue's native path (whose
    /// helper path rejoins through a reload stub, so its own write may stay unstored)?
    pub(super) fn mmxr_entry(&self, i: &Inst) -> bool {
        self.mmxr_on()
            && !self.mmx_run
            && i.op != Op::Emms
            && !i.lock
            && i.vex == 0
            && crate::interp::mmx::is_mmx(i)
            && !matches!(i.op, Op::Cvtpi(_))
            && crate::interp::mmx::enters_mmx_state(i)
            && Self::mmx_fast(i, self.cfg.avxq & AVXQ_FORMS != 0)
    }

    /// `Config::loop_steady`: may MMX instruction `i` run in the steady copy with the FLAGS2
    /// record pending (`Tr::f2_keeps` keeps it for no MMX form)? Inside a run (no prologue,
    /// whose helper path would write the record on one path alone), writing no guest register
    /// the record names: MMX code touches none of the lazy-flag registers, and a helper it calls
    /// writes the record first (`Tr::helper_inst`).
    pub(super) fn mmx_keeps_pend(&self, i: &Inst) -> bool {
        let Some(p) = self.f2 else {
            return true;
        };
        self.steady_head.is_some()
            && self.mmx_run
            && crate::interp::mmx::is_mmx(i)
            && i.op != Op::Emms
            && !i.lock
            && !matches!(i.ops[0], Operand::Gpr { num, .. } if p.guests & 1 << num != 0)
    }

    /// The forms [`Tr::mmx_body`] translates (`forms`: [`Config::avxq`]'s [`AVXQ_FORMS`]).
    pub(super) fn mmx_fast(i: &Inst, forms: bool) -> bool {
        match i.op {
            // XPERF-AVX: x264's MMX helper forms (PSADBW 47.5 M, PABSW 23.3 M, PSIGNW
            // 7.0 M, PMADDUBSW 2.2 M, PALIGNR 1.7 M, PMULHUW 0.9 M, PMULHRSW 0.5 M in a 25 s window)
            Op::Pi(Pi::MulHi16(_) | Pi::Maddwd | Pi::Sadbw) if forms => true,
            Op::Vx(
                Vx::Pabsb
                | Vx::Pabsw
                | Vx::Pabsd
                | Vx::Psignb
                | Vx::Psignw
                | Vx::Psignd
                | Vx::Pmaddubsw
                | Vx::Pmulhrsw
                | Vx::Phaddw
                | Vx::Phaddd
                | Vx::Phaddsw
                | Vx::Phsubw
                | Vx::Phsubd
                | Vx::Phsubsw
                | Vx::Palignr,
            ) if forms => true,
            Op::MovdQ | Op::MovqX | Op::Pshufw | Op::Pinsrw | Op::Pextrw | Op::Pmovmskb => true,
            Op::PshiftImm(..) => true,
            Op::Pi(p) => match p {
                Pi::ShlV(8) | Pi::ShrV(8) => true,
                Pi::ShlV(_) | Pi::ShrV(_) | Pi::SarV(_) => false,
                Pi::MulHi16(_) | Pi::Maddwd | Pi::Sadbw => false,
                _ => true,
            },
            Op::Vx(Vx::Pshufb) => true,
            // One game ran 44 M CVTPI2PS and 15 M CVTPS2PI a run through the
            // helper (games-steam.md)
            Op::Cvtpi(CvtPi::Pi2Ps) => matches!(i.ops[1], Operand::Mmx(_)),
            Op::Cvtpi(CvtPi::Ps2Pi(_)) => matches!(i.ops[1], Operand::Xmm(_) | Operand::Mem(_)),
            _ => false,
        }
    }

    /// MMn into GPR `r` (`Config::mmxv`: from its copy when a pool register holds it).
    fn mm_ld(&mut self, r: R, n: u8) {
        if self.mmxv()
            && let Some(v) = self.yc.mm_holder(n)
        {
            if counted() {
                MMXV_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.a.fmov_from_fp(true, r, v);
            return;
        }
        self.a.ldr_uoff(8, r, ST, mm(n));
    }

    /// An MMX source operand (MMn or m64) into GPR `r`.
    fn mm_src(&mut self, o: &Operand, r: R) {
        match *o {
            Operand::Mmx(n) => self.mm_ld(r, n),
            Operand::Mem(m) => self.ld(8, r, &m),
            _ => self.a.movz(true, r, 0, 0),
        }
    }

    /// MMn into vector register `v`'s low half, the upper half zero (`Config::mmxv`: from its
    /// copy when a pool register holds it, which an unstored value needs, `Config::mmxwb`).
    fn mm_vld(&mut self, v: V, n: u8) {
        if self.cfg.mmxv
            && let Some(h) = self.yc.mm_holder(n)
        {
            if counted() {
                MMXV_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.a.fmov_d(v, h);
            return;
        }
        self.a.vldr(8, v, ST, mm(n));
    }

    /// An MMX source operand into vector register `v` (low half; the upper half zero; a 4-byte
    /// memory operand, PUNPCKL*'s, zero-extended).
    fn mm_vsrc(&mut self, o: &Operand, v: V, addr: u64) {
        match *o {
            Operand::Mmx(n) => self.mm_vld(v, n),
            Operand::Mem(m) => self.vld(m.size, v, &m, false, addr),
            _ => self.a.vzero(v),
        }
    }

    /// MMn = GPR `r` (not X16/X17): the value, the sign/exponent once per run and the double
    /// (`Config::mmx_lazy`: no double; the run's first write marks every register's stale).
    fn mm_st(&mut self, n: u8, r: R) {
        let n = n & 7;
        self.a.str_uoff(8, r, ST, mm(n));
        self.yc.mm_drop(n);
        self.mm_mark(n);
        if !self.cfg.mmx_lazy {
            self.mm_double(n, r);
        }
    }

    /// After a store of MMn's value: its sign/exponent once per run (`Config::mmx_lazy`: and
    /// the run's `X87::st_stale` mark).
    fn mm_mark(&mut self, n: u8) {
        if self.mmx_se & 1 << n == 0 && self.mmxr_on() && self.mmx_se & STALE_SET != 0 {
            // (Config::mmxr: left to the next flush, which the state record says is owed)
            self.yc.owe_se(n);
            self.mmx_se |= 1 << n;
            return;
        }
        if self.mmx_se & 1 << n == 0 {
            self.a.movz(false, X17, 0xffff, 0);
            self.a.str_uoff(2, X17, ST, SE + 2 * n as u32);
            if self.cfg.mmx_lazy && self.mmx_se & STALE_SET == 0 {
                // st_stale's low byte = 0xff: the run's later writes, to any register, find
                // their bit set (only crate::x87::mmx_sync clears it, which nothing in a run
                // reaches: x87 instructions, FNINIT and the save/restore forms end it)
                self.a.str_uoff(1, X17, ST, STALE);
                self.mmx_se |= STALE_SET;
            }
            self.mmx_se |= 1 << n;
        }
    }

    /// MMn's x87 double from its value in GPR `r` (not X16/X17; without `Config::mmx_lazy`).
    fn mm_double(&mut self, n: u8, r: R) {
        // the double of (0xffff, r) as crate::x87::ext80_to_f64 gives it: integer bit clear ->
        // the real indefinite; else the top 52 fraction bits (1 when only lower bits are set,
        // 0 for the infinity), sign and exponent all ones
        let a = &mut self.a;
        a.ubfx(true, X16, r, 11, 52);
        a.lsl_imm(true, X17, r, 1);
        a.cmp_imm(true, X17, 0);
        a.cset(true, X17, Cond::Ne);
        a.cmp_imm(true, X16, 0);
        a.csel(true, X16, X17, X16, Cond::Eq);
        a.orr_imm(true, X16, X16, 0xfff0_0000_0000_0000);
        a.movz(true, X17, 0xfff8, 3);
        a.tst_imm(true, r, 1 << 63);
        a.csel(true, X16, X16, X17, Cond::Ne);
        a.str_uoff(8, X16, ST, STD + 8 * n as u32);
    }

    /// MMn = the low half of vector register `v`.
    fn mm_vst(&mut self, n: u8, v: V) {
        self.a.fmov_from_fp(true, MA, v);
        self.mm_st(n, MA);
    }

    /// `Config::mmxv` applies here: the block's own pass, outside deferred and x87 screen runs
    /// (whose passes restore the pool's YMM copies only).
    fn mmxv(&self) -> bool {
        self.cfg.mmxv && self.ymain && self.defer.is_none() && self.x87_scr.is_none()
    }

    /// MMXV: a pool register holding MMn (loaded into one unless one holds it); read only.
    fn mmv(&mut self, n: u8) -> V {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(v) = self.yc.mm_holder(n) {
            if counted() {
                MMXV_HITS.fetch_add(1, Relaxed);
            }
            return v;
        }
        let v = self.ytmp();
        self.a.vldr(8, v, ST, mm(n));
        self.yc.mm_set(v, n, false);
        if counted() {
            MMXV_LOADS.fetch_add(1, Relaxed);
        }
        v
    }

    /// MMXV: an MMX source operand in a register whose low 64 bits are its value (MMn's copy,
    /// else memory loaded into `v`, zero-extended).
    fn mmv_src(&mut self, o: &Operand, v: V, addr: u64) -> V {
        match *o {
            Operand::Mmx(n) => self.mmv(n),
            _ => {
                self.mm_vsrc(o, v, addr);
                v
            }
        }
    }

    /// MMXV: the register MMn's new value goes to: `s` when it holds MMn's copy alone (the
    /// result replaces it), else a free pool register.
    fn mmv_res(&mut self, n: u8, s: Option<V>) -> V {
        match s {
            Some(s) if self.yc.mm_sole(s, n) => {
                #[cfg(debug_assertions)]
                self.yc.mark_handed_out(s);
                s
            }
            _ => self.ytmp(),
        }
    }

    /// MMXV: MMn = the low half of pool register `v` (this instruction's), kept as its copy
    /// (`share`: beside the MMX registers `v` holds already, MOVQ mm, mm); stored unless the
    /// instruction keeps MMX values unstored (`Config::mmxwb`, [`Tr::mm_keeps`]).
    fn mmv_put(&mut self, n: u8, v: V, share: bool) {
        let n = n & 7;
        if !self.mm_defer {
            self.a.vstr(8, v, ST, mm(n));
        }
        self.mm_mark(n);
        if !self.cfg.mmx_lazy {
            self.a.fmov_from_fp(true, MA, v);
            self.mm_double(n, MA);
        }
        self.yc.mm_set(v, n, share);
        if self.mm_defer {
            self.yc.mm_mark_dirty(n);
            if counted() {
                MMXWB_DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// `Config::mmxr` applies to this block's own pass: with MMXWB, the state records
    /// (`Config::statemap`) and lazy doubles, outside deferred runs.
    pub(super) fn mmxr_on(&self) -> bool {
        self.mmxr_rule() && self.mmxwb_on()
    }

    /// [`Tr::mmxr_on`] but for the pass: the keeping rule ([`Tr::mm_keeps`]) is the same
    /// wherever the block loop asks it (unstored values exist only where MMXWB applies). Not in
    /// a block placed for `Config::loop_steady`'s copy, which owns the run's MMX state (the
    /// copy's records with values kept across raising forms broke statemap's rule).
    fn mmxr_rule(&self) -> bool {
        self.cfg.mmxr && self.cfg.mmx_lazy && self.sm && self.runs.is_empty() && !self.steady
    }

    /// `Config::mmxwb` applies to this instruction (and `Config::mmxv` does).
    pub(super) fn mmxwb_on(&self) -> bool {
        self.cfg.mmxwb && self.mmxv()
    }

    /// `Config::mmxwb`: may MMX values stay unstored across `i`? Only forms that can neither
    /// fault nor call out nor leave: the native MMX forms on registers inside a run (not its
    /// entry, which may take the helper; not EMMS or the conversions, whose rounding may), and
    /// LEA, NOP and the register MOVs. x87 forms, memory operands, branches and helpers never.
    pub(super) fn mm_keeps(&self, i: &Inst) -> bool {
        if i.lock || i.vex != 0 {
            return false;
        }
        if self.mmxr_rule() {
            // (Config::mmxr: the forms that may raise too; the state record names the values)
            if !crate::interp::mmx::is_mmx(i) {
                return avx::ywb_keeps(i, self.cfg.ycache_loop);
            }
            return self.mmx_run
                && !ends_run(i)
                && !matches!(i.op, Op::Cvtpi(_))
                && crate::interp::mmx::enters_mmx_state(i)
                && Self::mmx_fast(i, self.cfg.avxq & AVXQ_FORMS != 0);
        }
        if !crate::interp::mmx::is_mmx(i) {
            return match i.op {
                Op::Lea | Op::Nop => true,
                Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd => i
                    .ops
                    .iter()
                    .all(|o| matches!(o, Operand::Gpr { .. } | Operand::Imm(_) | Operand::None)),
                _ => false,
            };
        }
        self.mmx_run
            && !ends_run(i)
            && !matches!(i.op, Op::Cvtpi(_))
            && crate::interp::mmx::enters_mmx_state(i)
            && Self::mmx_fast(i, self.cfg.avxq & AVXQ_FORMS != 0)
            && !i.ops.iter().any(|o| matches!(o, Operand::Mem(_)))
    }

    /// MMXV's translations of [`Tr::mmx_fast`] forms: false (nothing emitted) for the forms
    /// [`Tr::mmx_body`] keeps (in GPRs, reading copies through [`Tr::mm_ld`]).
    fn mmxv_body(&mut self, addr: u64, i: &Inst) -> bool {
        let [d, src, third] = i.ops;
        let imm = if let Operand::Imm(v) = third {
            v as u32
        } else {
            0
        };
        match (i.op, d) {
            // MOVD/MOVQ mm, r/m32/64
            (Op::MovdQ, Operand::Mmx(n)) => {
                if !matches!(src, Operand::Gpr { .. } | Operand::Mem(_)) {
                    return false;
                }
                let v = self.ytmp();
                match src {
                    Operand::Gpr { num, size } => self.a.fmov_to_fp(size == 8, v, gp(num)),
                    Operand::Mem(m) => self.vld(i.size, v, &m, false, addr),
                    _ => unreachable!(),
                }
                self.mmv_put(n, v, false);
            }
            // MOVD/MOVQ r/m32/64, mm
            (Op::MovdQ, Operand::Mem(m)) => {
                let Operand::Mmx(s) = src else { return false };
                let v = self.mmv(s);
                self.vst(i.size, v, &m, false, addr);
            }
            (Op::MovdQ, Operand::Gpr { .. }) => {
                let Operand::Mmx(s) = src else { return false };
                let v = self.mmv(s);
                self.a.fmov_from_fp(i.size == 8, MA, v);
                self.write(&d, i.size, MA);
            }
            (Op::MovqX, Operand::Mmx(n)) => match src {
                // MOVQ mm, mm: the source's register holds both
                Operand::Mmx(s) => {
                    let v = self.mmv(s);
                    self.mmv_put(n, v, true);
                }
                Operand::Mem(m) => {
                    let v = self.ytmp();
                    self.vld(8, v, &m, false, addr);
                    self.mmv_put(n, v, false);
                }
                // MOVDQ2Q: stored from the XMM register (no copy: it is no pool register)
                Operand::Xmm(x) => {
                    self.a.vstr(8, x as V, ST, mm(n));
                    self.yc.mm_drop(n);
                    self.mm_mark(n & 7);
                    if !self.cfg.mmx_lazy {
                        self.a.fmov_from_fp(true, MA, x as V);
                        self.mm_double(n & 7, MA);
                    }
                }
                _ => return false,
            },
            // MOVQ2DQ: the upper half cleared (FMOV d)
            (Op::MovqX, Operand::Xmm(x)) => {
                let Operand::Mmx(s) = src else { return false };
                let v = self.mmv(s);
                self.a.fmov_d(x as V, v);
            }
            // MOVQ m64, mm / MOVNTQ
            (Op::MovqX, Operand::Mem(m)) => {
                let Operand::Mmx(s) = src else { return false };
                let v = self.mmv(s);
                self.vst(8, v, &m, false, addr);
            }
            (Op::PshiftImm(kind, w), Operand::Mmx(n)) => {
                let Operand::Imm(c) = src else { return false };
                let c = (c as u64 & 0xff) as u32;
                let bits = w as u32 * 8;
                let s = self.mmv(n);
                let c = if kind == 1 { c.min(bits - 1) } else { c };
                if c == 0 {
                    // the value as it is (still a write: the sign/exponent)
                    self.mmv_put(n, s, true);
                    return true;
                }
                let r = self.mmv_res(n, Some(s));
                match kind {
                    _ if c >= bits => self.a.vzero(r),
                    0 => self.a.ushr_v(w, r, s, c),
                    2 => self.a.shl_v(w, r, s, c),
                    _ => self.a.sshr_v(w, r, s, c),
                }
                self.mmv_put(n, r, false);
            }
            // the 64-bit lane forms on the low lane (D) and logic
            (
                Op::Pi(
                    p @ (Pi::And
                    | Pi::AndN
                    | Pi::Or
                    | Pi::Xor
                    | Pi::Add(8)
                    | Pi::Sub(8)
                    | Pi::MulUdq),
                ),
                Operand::Mmx(n),
            ) => {
                let b = self.mmv_src(&src, VB, addr);
                let s = self.mmv(n);
                let r = self.mmv_res(n, Some(s));
                let a = &mut self.a;
                match p {
                    Pi::And => a.vand(r, s, b),
                    Pi::AndN => a.vbic(r, b, s),
                    Pi::Or => a.vorr(r, s, b),
                    Pi::Xor => a.veor(r, s, b),
                    Pi::Add(_) => a.vadd(3, r, s, b),
                    Pi::Sub(_) => a.vsub(3, r, s, b),
                    _ => a.mull(false, false, 2, r, s, b),
                }
                self.mmv_put(n, r, false);
            }
            (Op::Pi(Pi::ShlV(_) | Pi::ShrV(_) | Pi::SarV(_)), _) => return false,
            (Op::Pi(p @ (Pi::MulHi16(_) | Pi::Maddwd | Pi::Sadbw)), Operand::Mmx(n)) => {
                let b = self.mmv_src(&src, VB, addr);
                let s = self.mmv(n);
                let r = self.mmv_res(n, Some(s));
                let a = &mut self.a;
                match p {
                    Pi::Sadbw => {
                        a.abd(false, 0, r, s, b);
                        a.uaddlv_8b(r, r);
                    }
                    Pi::Maddwd => {
                        a.mull(true, false, 1, r, s, b);
                        a.addp(2, r, r, r);
                    }
                    Pi::MulHi16(signed) => {
                        a.mull(signed, false, 1, r, s, b);
                        a.shrn_h(r, r, 16);
                    }
                    _ => unreachable!(),
                }
                self.mmv_put(n, r, false);
            }
            (
                Op::Vx(
                    v @ (Vx::Pabsb
                    | Vx::Pabsw
                    | Vx::Pabsd
                    | Vx::Psignb
                    | Vx::Psignw
                    | Vx::Psignd
                    | Vx::Pmaddubsw
                    | Vx::Pmulhrsw
                    | Vx::Phaddw
                    | Vx::Phaddd
                    | Vx::Phaddsw
                    | Vx::Phsubw
                    | Vx::Phsubd
                    | Vx::Phsubsw),
                ),
                Operand::Mmx(n),
            ) => {
                let b = self.mmv_src(&src, VB, addr);
                if let Some(sz) = match v {
                    Vx::Pabsb => Some(0),
                    Vx::Pabsw => Some(1),
                    Vx::Pabsd => Some(2),
                    _ => None,
                } {
                    // (unary: the destination's old value is not read)
                    let s = self.yc.mm_holder(n);
                    let r = self.mmv_res(n, s);
                    self.a.abs_v(sz, r, b);
                    self.mmv_put(n, r, false);
                    return true;
                }
                let s = self.mmv(n);
                let r = self.mmv_res(n, Some(s));
                let psign_t = (self.cfg.vra && matches!(v, Vx::Psignb | Vx::Psignw | Vx::Psignd))
                    .then(|| self.ytmp());
                let a = &mut self.a;
                match v {
                    // every read of the source and the destination before the result's write
                    Vx::Psignb | Vx::Psignw | Vx::Psignd => {
                        let sz = match v {
                            Vx::Psignb => 0,
                            Vx::Psignw => 1,
                            _ => 2,
                        };
                        if let Some(t) = psign_t {
                            a.cmlt0_v(sz, VT, b);
                            a.neg_v(sz, t, s);
                            a.bif(t, s, VT);
                            a.cmeq0_v(sz, VT, b);
                            a.vbic(r, t, VT);
                        } else {
                            a.cmlt0_v(sz, 20, b);
                            a.cmeq0_v(sz, 21, b);
                            a.neg_v(sz, 22, s);
                            a.bif(22, s, 20);
                            a.vbic(r, 22, 21);
                        }
                    }
                    // (the source's bytes widened first: it may be the destination's register)
                    Vx::Pmaddubsw => {
                        let t = if self.cfg.vra { VT } else { 20 };
                        a.xtl(true, 0, t, b);
                        a.xtl(false, 0, r, s);
                        a.mul_v(1, r, r, t);
                        a.addlp(true, 1, r, r);
                        a.sqxtn(1, false, r, r);
                    }
                    Vx::Pmulhrsw => {
                        a.mull(true, false, 1, r, s, b);
                        a.rshrn_h(false, r, r, 15);
                    }
                    _ => {
                        let sz = if matches!(v, Vx::Phaddd | Vx::Phsubd) {
                            2
                        } else {
                            1
                        };
                        if r != s {
                            a.vmov(r, s);
                        }
                        a.ins(8, r, 1, b, 0);
                        match v {
                            Vx::Phaddw | Vx::Phaddd => a.addp(sz, r, r, r),
                            _ => {
                                let (t0, t1) = if self.cfg.vra { (VT, VB) } else { (20, 21) };
                                a.uzp1(sz, t0, r, r);
                                a.uzp2(sz, t1, r, r);
                                match v {
                                    Vx::Phaddsw => a.sqadd(sz, r, t0, t1),
                                    Vx::Phsubsw => a.sqsub(sz, r, t0, t1),
                                    _ => a.vsub(sz, r, t0, t1),
                                }
                            }
                        }
                    }
                }
                self.mmv_put(n, r, false);
            }
            (
                Op::Pi(
                    p @ (Pi::Add(_)
                    | Pi::Sub(_)
                    | Pi::AddSat(..)
                    | Pi::SubSat(..)
                    | Pi::CmpEq(_)
                    | Pi::CmpGt(_)
                    | Pi::MulLo16
                    | Pi::MinU8
                    | Pi::MaxU8
                    | Pi::MinS16
                    | Pi::MaxS16
                    | Pi::Avg(_)
                    | Pi::UnpackLo(_)
                    | Pi::UnpackHi(_)
                    | Pi::PackSs(_)
                    | Pi::PackUs16),
                ),
                Operand::Mmx(n),
            ) => {
                let b = self.mmv_src(&src, VB, addr);
                let s = self.mmv(n);
                let r = self.mmv_res(n, Some(s));
                let sz = |w: u8| w.trailing_zeros();
                let a = &mut self.a;
                match p {
                    Pi::Add(w) => a.vadd(sz(w), r, s, b),
                    Pi::Sub(w) => a.vsub(sz(w), r, s, b),
                    Pi::AddSat(w, true) => a.sqadd(sz(w), r, s, b),
                    Pi::AddSat(w, false) => a.uqadd(sz(w), r, s, b),
                    Pi::SubSat(w, true) => a.sqsub(sz(w), r, s, b),
                    Pi::SubSat(w, false) => a.uqsub(sz(w), r, s, b),
                    Pi::CmpEq(w) => a.cmeq(sz(w), r, s, b),
                    Pi::CmpGt(w) => a.cmgt(sz(w), r, s, b),
                    Pi::MulLo16 => a.vmul(1, r, s, b),
                    Pi::MinU8 => a.umin(0, r, s, b),
                    Pi::MaxU8 => a.umax(0, r, s, b),
                    Pi::MinS16 => a.smin(1, r, s, b),
                    Pi::MaxS16 => a.smax(1, r, s, b),
                    Pi::Avg(w) => a.urhadd(sz(w), r, s, b),
                    Pi::UnpackLo(w) => a.zip1(sz(w), r, s, b),
                    // the 16-byte interleave's high half
                    Pi::UnpackHi(w) => {
                        a.zip1(sz(w), VT, s, b);
                        a.ins(8, r, 0, VT, 1);
                    }
                    // [dest, src] narrowed: the destination's lanes, then the source's
                    Pi::PackSs(_) | Pi::PackUs16 => {
                        if r != s {
                            a.vmov(r, s);
                        }
                        a.ins(8, r, 1, b, 0);
                        match p {
                            Pi::PackSs(w) => a.sqxtn(if w == 4 { 1 } else { 0 }, false, r, r),
                            _ => a.sqxtun(0, false, r, r),
                        }
                    }
                    _ => unreachable!(),
                }
                self.mmv_put(n, r, false);
            }
            (Op::Pshufw, Operand::Mmx(n)) => {
                let b = self.mmv_src(&src, VB, addr);
                // (lane by lane: never into the source's register)
                let s = self.yc.mm_holder(n).filter(|&s| s != b);
                let r = self.mmv_res(n, s);
                for k in 0..4 {
                    self.a.ins(2, r, k, b, (imm >> (2 * k)) & 3);
                }
                self.mmv_put(n, r, false);
            }
            // CVTPI2PS xmm, mm: the copy's upper half cleared first (its lanes would raise
            // MXCSR flags)
            (Op::Cvtpi(CvtPi::Pi2Ps), Operand::Xmm(x)) => {
                let Operand::Mmx(s) = src else { return false };
                let v = self.mmv(s);
                self.a.fmov_d(VB, v);
                self.a.scvtf_4s(VB, VB);
                self.a.ins(8, x as V, 0, VB, 0);
            }
            (Op::Vx(Vx::Pshufb), Operand::Mmx(n)) => {
                let b = self.mmv_src(&src, VB, addr);
                let s = self.mmv(n);
                let r = self.mmv_res(n, Some(s));
                let t = if self.cfg.vra { VT } else { 20 };
                self.a.movi_16b(t, 0x87);
                self.a.vand(t, b, t);
                self.a.tbl1(r, s, t);
                self.mmv_put(n, r, false);
            }
            _ => return false,
        }
        true
    }

    /// Emit `i` (an [`Tr::mmx_fast`] form); false when there is no code for it (nothing that
    /// changes guest state was emitted then).
    fn mmx_body(&mut self, addr: u64, i: &Inst) -> bool {
        let [d, src, third] = i.ops;
        let imm = if let Operand::Imm(v) = third {
            v as u32
        } else {
            0
        };
        match (i.op, d) {
            // MOVD/MOVQ mm, r/m32/64
            (Op::MovdQ, Operand::Mmx(n)) => {
                match src {
                    Operand::Gpr { num, size } => self.a.mov(size == 8, MA, gp(num)),
                    Operand::Mem(m) => self.ld(i.size, MA, &m),
                    _ => self.a.movz(true, MA, 0, 0),
                }
                self.mm_st(n, MA);
            }
            // MOVD/MOVQ r/m32/64, mm
            (Op::MovdQ, _) => {
                let Operand::Mmx(s) = src else { return false };
                self.mm_ld(MA, s);
                self.write(&d, i.size, MA);
            }
            (Op::MovqX, Operand::Mmx(n)) => {
                match src {
                    // MOVDQ2Q
                    Operand::Xmm(x) => self.a.fmov_from_fp(true, MA, x as V),
                    _ => self.mm_src(&src, MA),
                }
                self.mm_st(n, MA);
            }
            // MOVQ2DQ: the upper half cleared
            (Op::MovqX, Operand::Xmm(x)) => {
                let Operand::Mmx(s) = src else { return false };
                self.mm_vld(x as V, s);
            }
            // MOVQ m64, mm / MOVNTQ
            (Op::MovqX, Operand::Mem(m)) => {
                self.mm_src(&src, MA);
                self.st(8, MA, &m);
            }
            (Op::Pextrw, _) => {
                let Operand::Mmx(s) = src else { return false };
                self.mm_ld(MA, s);
                self.a.ubfx(true, MA, MA, 16 * (imm & 3), 16);
                self.write(&d, 4, MA);
            }
            // PMOVMSKB: the byte sign bits gathered by a multiply into the top byte
            (Op::Pmovmskb, _) => {
                let Operand::Mmx(s) = src else { return false };
                self.mm_ld(MA, s);
                self.a.and_imm(true, MA, MA, 0x8080_8080_8080_8080);
                self.a.mov_imm(true, X16, 0x0002_0408_1020_4081);
                self.a.mul(true, MA, MA, X16);
                self.a.lsr_imm(true, MA, MA, 56);
                self.write(&d, 4, MA);
            }
            (Op::Pinsrw, Operand::Mmx(n)) => {
                let v = self.read(&src, 2, MB);
                let v = if v == MA {
                    self.a.mov(true, MB, MA);
                    MB
                } else {
                    v
                };
                self.mm_ld(MA, n);
                self.a.bfi(true, MA, v, 16 * (imm & 3), 16);
                self.mm_st(n, MA);
            }
            (Op::PshiftImm(kind, w), Operand::Mmx(n)) => {
                let Operand::Imm(c) = src else { return false };
                let c = (c as u64 & 0xff) as u32;
                let bits = w as u32 * 8;
                if w == 8 {
                    self.mm_ld(MA, n);
                    match kind {
                        _ if c >= 64 => self.a.movz(true, MA, 0, 0),
                        _ if c == 0 => {}
                        0 => self.a.lsr_imm(true, MA, MA, c),
                        _ => self.a.lsl_imm(true, MA, MA, c),
                    }
                    self.mm_st(n, MA);
                } else {
                    self.mm_vld(VT, n);
                    match kind {
                        0 | 2 if c >= bits => self.a.vzero(VT),
                        0 | 2 if c == 0 => {}
                        0 => self.a.ushr_v(w, VT, VT, c),
                        2 => self.a.shl_v(w, VT, VT, c),
                        _ => {
                            let c = c.min(bits - 1);
                            if c != 0 {
                                self.a.sshr_v(w, VT, VT, c);
                            }
                        }
                    }
                    self.mm_vst(n, VT);
                }
            }
            // PSLLQ / PSRLQ mm, mm/m64: counts of 64 and more give zero
            (Op::Pi(p @ (Pi::ShlV(8) | Pi::ShrV(8))), Operand::Mmx(n)) => {
                self.mm_src(&src, MB);
                self.mm_ld(MA, n);
                if matches!(p, Pi::ShlV(_)) {
                    self.a.lslv(true, X16, MA, MB);
                } else {
                    self.a.lsrv(true, X16, MA, MB);
                }
                self.a.cmp_imm(true, MB, 64);
                self.a.csel(true, MA, X16, ZR, Cond::Lo);
                self.mm_st(n, MA);
            }
            // 64-bit lanes and logic in GPRs
            (
                Op::Pi(
                    p @ (Pi::And
                    | Pi::AndN
                    | Pi::Or
                    | Pi::Xor
                    | Pi::Add(8)
                    | Pi::Sub(8)
                    | Pi::MulUdq),
                ),
                Operand::Mmx(n),
            ) => {
                self.mm_src(&src, MB);
                self.mm_ld(MA, n);
                let a = &mut self.a;
                match p {
                    Pi::And => a.and(true, MA, MA, MB),
                    Pi::AndN => a.bic(true, MA, MB, MA),
                    Pi::Or => a.orr(true, MA, MA, MB),
                    Pi::Xor => a.eor(true, MA, MA, MB),
                    Pi::Add(_) => a.add(true, MA, MA, MB),
                    Pi::Sub(_) => a.sub(true, MA, MA, MB),
                    _ => a.umull(MA, MA, MB),
                }
                self.mm_st(n, MA);
            }
            // PALIGNR mm, mm/m64, imm8: (dest:src) >> 8 * imm8 bytes, the low quadword (EXTR of
            // the pair, or the destination shifted, or zero from 16 on)
            (Op::Vx(Vx::Palignr), Operand::Mmx(n)) => {
                let c = imm & 0xff;
                self.mm_src(&src, MB);
                self.mm_ld(MA, n);
                match c {
                    0 => self.a.mov(true, MA, MB),
                    1..8 => self.a.extr(true, MA, MA, MB, 8 * c),
                    8 => {}
                    9..16 => self.a.lsr_imm(true, MA, MA, 8 * (c - 8)),
                    _ => self.a.movz(true, MA, 0, 0),
                }
                self.mm_st(n, MA);
            }
            // the other MMX forms of Config::avxq's AVXQ_FORMS: the 128-bit sequences of
            // Tr::sse on the low halves (the loads zeroed the upper ones)
            (Op::Pi(p @ (Pi::MulHi16(_) | Pi::Maddwd | Pi::Sadbw)), Operand::Mmx(n)) => {
                self.mm_vsrc(&src, VB, addr);
                self.mm_vld(VT, n);
                let a = &mut self.a;
                match p {
                    // the eight bytes' absolute differences summed into the low word (UADDLV
                    // zeroes the rest)
                    Pi::Sadbw => {
                        a.abd(false, 0, VT, VT, VB);
                        a.uaddlv_8b(VT, VT);
                    }
                    // the signed 32-bit products' pairwise sums (wrapping, as x86's)
                    Pi::Maddwd => {
                        a.mull(true, false, 1, VT, VT, VB);
                        a.addp(2, VT, VT, VT);
                    }
                    // PMULHW (true) / PMULHUW: the products' high halves
                    Pi::MulHi16(signed) => {
                        a.mull(signed, false, 1, VT, VT, VB);
                        a.shrn_h(VT, VT, 16);
                    }
                    _ => unreachable!(),
                }
                self.mm_vst(n, VT);
            }
            (Op::Vx(v), Operand::Mmx(n)) if v != Vx::Pshufb => {
                let psign_t = (self.cfg.vra && matches!(v, Vx::Psignb | Vx::Psignw | Vx::Psignd))
                    .then(|| (self.ytmp(), self.ytmp()));
                let phadd_t = (self.cfg.vra
                    && matches!(v, Vx::Phaddsw | Vx::Phsubw | Vx::Phsubd | Vx::Phsubsw))
                .then(|| self.ytmp());
                self.mm_vsrc(&src, VB, addr);
                self.mm_vld(VT, n);
                let a = &mut self.a;
                match v {
                    Vx::Pabsb | Vx::Pabsw | Vx::Pabsd => {
                        let sz = match v {
                            Vx::Pabsb => 0,
                            Vx::Pabsw => 1,
                            _ => 2,
                        };
                        a.abs_v(sz, VT, VB);
                    }
                    // negated where the source's lane is negative, zeroed where it is zero
                    Vx::Psignb | Vx::Psignw | Vx::Psignd => {
                        let sz = match v {
                            Vx::Psignb => 0,
                            Vx::Psignw => 1,
                            _ => 2,
                        };
                        if let Some((t1, t2)) = psign_t {
                            a.cmlt0_v(sz, t1, VB);
                            a.cmeq0_v(sz, VB, VB);
                            a.neg_v(sz, t2, VT);
                            a.bif(t2, VT, t1);
                            a.vbic(VT, t2, VB);
                        } else {
                            a.cmlt0_v(sz, 20, VB);
                            a.cmeq0_v(sz, 21, VB);
                            a.neg_v(sz, 22, VT);
                            a.bif(22, VT, 20);
                            a.vbic(VT, 22, 21);
                        }
                    }
                    // unsigned destination bytes times signed source bytes (each product fits
                    // 16 bits), adjacent products summed with signed saturation
                    Vx::Pmaddubsw => {
                        let t = if self.cfg.vra { VB } else { 20 };
                        a.xtl(false, 0, VT, VT);
                        a.xtl(true, 0, t, VB);
                        a.mul_v(1, VT, VT, t);
                        a.addlp(true, 1, VT, VT);
                        a.sqxtn(1, false, VT, VT);
                    }
                    // (p + 2^14) >> 15 truncated: x86's rounding, -32768 * -32768 wrapping
                    Vx::Pmulhrsw => {
                        a.mull(true, false, 1, VT, VT, VB);
                        a.rshrn_h(false, VT, VT, 15);
                    }
                    // the destination's pairs, then the source's: [dest, src] as one register
                    Vx::Phaddw | Vx::Phaddd => {
                        let sz = if v == Vx::Phaddd { 2 } else { 1 };
                        a.ins(8, VT, 1, VB, 0);
                        a.addp(sz, VT, VT, VT);
                    }
                    Vx::Phaddsw | Vx::Phsubw | Vx::Phsubd | Vx::Phsubsw => {
                        let sz = if v == Vx::Phsubd { 2 } else { 1 };
                        let (t0, t1) = match phadd_t {
                            Some(t1) => (VB, t1),
                            None => (20, 21),
                        };
                        a.ins(8, VT, 1, VB, 0);
                        a.uzp1(sz, t0, VT, VT);
                        a.uzp2(sz, t1, VT, VT);
                        match v {
                            Vx::Phaddsw => a.sqadd(sz, VT, t0, t1),
                            Vx::Phsubsw => a.sqsub(sz, VT, t0, t1),
                            _ => a.vsub(sz, VT, t0, t1),
                        }
                    }
                    _ => return false,
                }
                self.mm_vst(n, VT);
            }
            (Op::Pi(p), Operand::Mmx(n)) => {
                self.mm_vsrc(&src, VB, addr);
                self.mm_vld(VT, n);
                let sz = |w: u8| w.trailing_zeros();
                let a = &mut self.a;
                match p {
                    Pi::Add(w) => a.vadd(sz(w), VT, VT, VB),
                    Pi::Sub(w) => a.vsub(sz(w), VT, VT, VB),
                    Pi::AddSat(w, true) => a.sqadd(sz(w), VT, VT, VB),
                    Pi::AddSat(w, false) => a.uqadd(sz(w), VT, VT, VB),
                    Pi::SubSat(w, true) => a.sqsub(sz(w), VT, VT, VB),
                    Pi::SubSat(w, false) => a.uqsub(sz(w), VT, VT, VB),
                    Pi::CmpEq(w) => a.cmeq(sz(w), VT, VT, VB),
                    Pi::CmpGt(w) => a.cmgt(sz(w), VT, VT, VB),
                    Pi::MulLo16 => a.vmul(1, VT, VT, VB),
                    Pi::MinU8 => a.umin(0, VT, VT, VB),
                    Pi::MaxU8 => a.umax(0, VT, VT, VB),
                    Pi::MinS16 => a.smin(1, VT, VT, VB),
                    Pi::MaxS16 => a.smax(1, VT, VT, VB),
                    Pi::Avg(w) => a.urhadd(sz(w), VT, VT, VB),
                    // the 16-byte interleave of the low halves: its low half is the low
                    // unpack, its high half the high one
                    Pi::UnpackLo(w) => a.zip1(sz(w), VT, VT, VB),
                    Pi::UnpackHi(w) => {
                        a.zip1(sz(w), VT, VT, VB);
                        a.umov_d1(MA, VT);
                        self.mm_st(n, MA);
                        return true;
                    }
                    // [dest, src] narrowed: the destination's lanes, then the source's
                    Pi::PackSs(w) => {
                        a.ins(8, VT, 1, VB, 0);
                        a.sqxtn(if w == 4 { 1 } else { 0 }, false, VT, VT);
                    }
                    Pi::PackUs16 => {
                        a.ins(8, VT, 1, VB, 0);
                        a.sqxtun(0, false, VT, VT);
                    }
                    _ => return false, // (mmx_fast excludes the rest)
                }
                self.mm_vst(n, VT);
            }
            (Op::Pshufw, Operand::Mmx(n)) => {
                self.mm_vsrc(&src, VB, addr);
                for k in 0..4 {
                    self.a.ins(2, VT, k, VB, (imm >> (2 * k)) & 3);
                }
                self.mm_vst(n, VT);
            }
            // CVTPI2PS xmm, mm: two int32 to singles, rounded by FPCR (to nearest: MXCSR's RC is
            // not modelled for float results, as CVTDQ2PS and the interpreter), PE from the
            // host FPSR; the upper half kept. (The source's zero upper half converts exactly.)
            (Op::Cvtpi(CvtPi::Pi2Ps), Operand::Xmm(x)) => {
                self.mm_vsrc(&src, VB, addr);
                self.a.scvtf_4s(VB, VB);
                self.a.ins(8, x as V, 0, VB, 0);
            }
            // CVTPS2PI / CVTTPS2PI mm, xmm/m64: as CVTPS2DQ on the two low singles (the upper
            // lanes zeroed first: their conversion would raise host flags, MXCSR's), NaN and
            // out-of-range lanes the integer indefinite; the non-truncating form under a
            // directed MXCSR.RC takes the interpreter (after the MMX-state entry above, which
            // the helper's own entry repeats: the same state).
            (Op::Cvtpi(CvtPi::Ps2Pi(trunc)), Operand::Mmx(n)) => {
                if !matches!(src, Operand::Xmm(_) | Operand::Mem(_)) {
                    return false;
                }
                let (t20, t21, t19) = if self.cfg.vra {
                    (self.ytmp(), self.ytmp(), VB)
                } else {
                    (20, 21, 19)
                };
                match src {
                    Operand::Xmm(x) => self.a.fmov_d(VB, x as V),
                    Operand::Mem(m) => self.vld(8, VB, &m, false, addr),
                    _ => unreachable!(),
                }
                let rc = (!trunc).then(|| self.rc_not_nearest());
                self.a.fcvt_4s(trunc, VT, VB);
                self.a.mov_imm(false, X16, 0x7fff_ffff);
                self.a.dup_gpr(false, t20, X16);
                self.a.cmeq(2, t21, VT, t20);
                self.a.fcmeq_v(false, t19, VB, VB);
                self.a.vbic(t19, t19, t21);
                self.a.vnot(t20, t20);
                self.a.bsl(t19, VT, t20);
                self.mm_vst(n, t19);
                if let Some(p) = rc {
                    self.slow_tail(addr, i, p);
                }
            }
            // PSHUFB mm: an index with bit 7 gives 0, else the low 3 bits pick (TBL over the
            // zero-extended 16-byte register gives 0 for indices 0x80.. as well)
            (Op::Vx(Vx::Pshufb), Operand::Mmx(n)) => {
                let t = if self.cfg.vra { self.ytmp() } else { 20 };
                self.mm_vsrc(&src, VB, addr);
                self.mm_vld(VT, n);
                self.a.movi_16b(t, 0x87);
                self.a.vand(VB, VB, t);
                self.a.tbl1(VB, VT, VB);
                self.mm_vst(n, VB);
            }
            _ => return false,
        }
        true
    }
}
