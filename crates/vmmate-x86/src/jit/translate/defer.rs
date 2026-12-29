//! Deferred exact-NaN checks: one check per run of float operations (x86-emulator.md 10.38).
//!
//! x86 and Arm agree on every float result but NaNs: x86 propagates the first operand's NaN
//! (quieted) and returns the negative "real indefinite" for an invalid operation, Arm
//! prefers a signalling NaN and returns the positive default NaN. Generated code therefore
//! checks every packed and scalar ADD/SUB/MUL/DIV/SQRT result for a NaN lane (FMAXV, FCMP,
//! B.VS) and fixes the rare NaN out of line (`Tr::nan_check`). Without FEAT_AFP the check
//! costs 3-4 instructions behind the result on the critical path of every operation; in
//! a CPU renderer 30 % of the hot blocks' samples sat behind it (10.37).
//!
//! A *run* is a stretch of a block whose instructions change nothing but XMM/YMM registers and
//! general registers loaded from memory, with at least two checked operations of one
//! precision ([`plan`]). Within a run:
//! - first pass: each checked operation folds its result lanes into the accumulator [`ACC`]
//!   (off the critical path: a lane of the accumulator holding a NaN keeps it, the others take
//!   the result, FCMEQ + BIT, never FMAX, which on a thread in the x86-64 compatibility mode
//!   returns the second operand for a NaN; under `Config::nan_acc2` into [`ACC`] and [`ACC2`]
//!   in turn, both written by the first, so independent operations are not chained on one
//!   accumulator); one NaN-lane reduction ([`Asm::nan_lanes`]) and branch at the run's end
//!   (after one FCMEQ + BSL folding the two). A NaN produced in the run has Arm's bits until then, and nothing outside the run
//!   has seen it: the run's instructions only move NaN lanes around (copies, MIN/MAX
//!   selections, compare masks that depend on NaN-ness only) and raise the same MXCSR flags
//!   whatever the NaN's bits.
//! - registers the run reads before it writes them (its own inputs) are saved to the enter
//!   frame ([`super::super::FRAME_SAVE`]) at their first write, so the run can start again;
//!   general registers it reads are never written in it (such a run is cut before the write).
//! - on a NaN, the rollback restores those registers (and the YMM upper halves in the state,
//!   and the pool's copies of them) and runs the second pass: the same instructions
//!   translated again with a check and fixup per operation, out of line, which joins the
//!   first pass after its check. Memory is never written in a run, and loads read again see a
//!   later but valid state.
//! - every way out of the first pass after the accumulator holds a result goes through the
//!   rollback when it holds a NaN: a guest fault exit tests it first ([`Tr::run_fault_check`]),
//!   and a host page fault finds the run in a table at the end of the block's code
//!   ([`rollback_for`], read by the guest-fault handler), so a fault is raised with x86's
//!   NaN bits in the registers.
//!
//! A run whose translation does not hold (an instruction that took the interpreter helper,
//! or second-pass translation state different from the first's) makes the translator start
//! the block again without runs ([`super::DEFER_RETRIES`]).

use super::avx::{ACC, ACC2, YCache, hi_off};
use super::*;

/// The registers an instruction reads and writes (bit n: register n).
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Rw {
    lo_r: u16,
    lo_w: u16,
    hi_r: u16,
    hi_w: u16,
    g_r: u16,
    g_w: u16,
}

fn bit(n: u8) -> u16 {
    1 << (n & 15)
}

fn mem_regs(m: &Mem) -> u16 {
    let mut r = 0;
    if m.base < 16 {
        r |= bit(m.base);
    }
    if m.index < 16 {
        r |= bit(m.index);
    }
    r
}

/// An instruction that may be part of a run: `(Some(double) for a checked float operation,
/// what it reads and writes)`. Only forms translated natively, writing no memory and no flags,
/// whose results differ between x86 and the first pass in NaN lanes only (or not at all).
fn class(i: &Inst) -> Option<(Option<bool>, Rw)> {
    if i.lock || i.rep != Rep::None {
        return None;
    }
    let [d, s, t] = i.ops;
    let imm = if let Operand::Imm(v) = t { v } else { 0 };
    let w256 = i.vex == 2;
    let mut rw = Rw::default();
    // a vector source: register (its upper half too for 256-bit forms) or memory
    let src = |rw: &mut Rw, hi: bool| -> bool {
        match s {
            Operand::Xmm(n) => {
                rw.lo_r |= bit(n);
                if hi {
                    rw.hi_r |= bit(n);
                }
                true
            }
            Operand::Mem(m) => {
                rw.g_r |= mem_regs(&m);
                true
            }
            _ => false,
        }
    };
    let gsrc = |rw: &mut Rw| -> bool {
        match s {
            Operand::Gpr { num, size: 4 | 8 } => {
                rw.g_r |= bit(num);
                true
            }
            Operand::Mem(m) => {
                rw.g_r |= mem_regs(&m);
                true
            }
            Operand::Imm(_) => true,
            _ => false,
        }
    };
    // a vector destination: VEX forms write the upper half too (zero for VEX.128)
    let dst = |rw: &mut Rw, dn: u8| {
        rw.lo_w |= bit(dn);
        if i.vex != 0 {
            rw.hi_w |= bit(dn);
        }
    };
    match i.op {
        Op::Fp(op, ty) if !matches!(op, FpOp::Rcp | FpOp::Rsqrt) => {
            let Operand::Xmm(dn) = d else { return None };
            let scalar = matches!(ty, FpTy::Ss | FpTy::Sd);
            let dbl = matches!(ty, FpTy::Sd | FpTy::Pd);
            if !src(&mut rw, w256) {
                return None;
            }
            // (packed SQRT is unary; the other forms read the destination, or VEX's vvvv)
            if !(op == FpOp::Sqrt && !scalar) {
                if i.vex == 0 {
                    rw.lo_r |= bit(dn);
                } else {
                    rw.lo_r |= bit(i.vreg);
                    if w256 {
                        rw.hi_r |= bit(i.vreg);
                    }
                }
            }
            dst(&mut rw, dn);
            let checked = !matches!(op, FpOp::Min | FpOp::Max);
            Some((checked.then_some(dbl), rw))
        }
        // compare masks depend on NaN-ness only (the translated predicates, as avx::lane_ok)
        Op::Cmpf(ty)
            if imm < 8 && (matches!(ty, FpTy::Ss | FpTy::Sd) || !matches!(imm & 7, 3 | 7)) =>
        {
            let Operand::Xmm(dn) = d else { return None };
            if !src(&mut rw, w256) {
                return None;
            }
            if i.vex == 0 {
                rw.lo_r |= bit(dn);
            } else {
                rw.lo_r |= bit(i.vreg);
                if w256 {
                    rw.hi_r |= bit(i.vreg);
                }
            }
            dst(&mut rw, dn);
            Some((None, rw))
        }
        Op::MovX { .. } => {
            let Operand::Xmm(dn) = d else { return None };
            if !src(&mut rw, w256) {
                return None;
            }
            dst(&mut rw, dn);
            Some((None, rw))
        }
        Op::Movss | Op::Movsd => {
            let Operand::Xmm(dn) = d else { return None };
            match (i.vex, s) {
                // (register forms merge into the destination, VEX's into vvvv's copy)
                (0, Operand::Xmm(sn)) => rw.lo_r |= bit(dn) | bit(sn),
                (0, Operand::Mem(m)) => rw.g_r |= mem_regs(&m),
                (_, Operand::Xmm(sn)) => rw.lo_r |= bit(i.vreg) | bit(sn),
                _ => return None,
            }
            dst(&mut rw, dn);
            Some((None, rw))
        }
        Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd if i.vex == 0 => {
            let Operand::Gpr { num, size: 4 | 8 } = d else {
                return None;
            };
            if !gsrc(&mut rw) {
                return None;
            }
            rw.g_w |= bit(num);
            Some((None, rw))
        }
        Op::Lea if i.vex == 0 => {
            let (Operand::Gpr { num, size: 4 | 8 }, Operand::Mem(m)) = (d, s) else {
                return None;
            };
            rw.g_r |= mem_regs(&m);
            rw.g_w |= bit(num);
            Some((None, rw))
        }
        Op::Nop | Op::Fwait => {
            // (a prefetch's address registers: Config::prefetch)
            if let Operand::Mem(m) = i.ops[0] {
                rw.g_r |= mem_regs(&m);
            }
            Some((None, rw))
        }
        _ => None,
    }
}

/// Config::shuf_single: the XMM registers `i` writes (bit n: XMM n), None when not known (the
/// caller then forgets every copy, [`Tr::xeq_note`]): exact for the instructions a run holds
/// ([`class`]), SHUFPS and PSHUFD, stores from XMM registers and Jcc.
pub(super) fn xmm_writes(i: &Inst) -> Option<u16> {
    if let Some((_, rw)) = class(i) {
        return Some(rw.lo_w);
    }
    if i.lock || i.rep != Rep::None {
        return None;
    }
    match (i.op, i.ops[0], i.ops[1]) {
        (Op::Shufps | Op::Pshufd, Operand::Xmm(d), _) if i.vex == 0 => Some(bit(d)),
        (Op::MovX { .. } | Op::Movss | Op::Movsd, Operand::Mem(_), Operand::Xmm(_)) => Some(0),
        (Op::Jcc, ..) => Some(0),
        _ => None,
    }
}

/// A run of the block's instructions `[k0, k1)` ([`plan`]).
#[derive(Clone, Debug)]
pub(super) struct RunPlan {
    pub k0: usize,
    pub k1: usize,
    /// The checked operations' precision (the accumulator's lanes).
    pub dbl: bool,
    /// Registers read before they are written in the run, and written: saved at the run's
    /// start, restored by the rollback (XMM values, YMM upper halves).
    pub save_lo: u16,
    pub save_hi: u16,
    /// YMM upper halves the run writes.
    pub hi_w: u16,
}

/// The runs of a block's instructions (`(address, instruction, threaded jump)`), in order: maximal
/// stretches of [`class`]ified instructions with two or more checked operations of one
/// precision, cut before a write to a general register an earlier instruction of the run
/// read (the second pass would see the new value), ending at their last checked operation.
/// (`cls`: room for the instructions' classes, [`super::Scratch`])
pub(super) fn plan(
    insts: &[(u64, Inst, bool)],
    cls: &mut Vec<Option<(Option<bool>, Rw)>>,
) -> Vec<RunPlan> {
    let n = insts.len();
    cls.clear();
    cls.extend(insts.iter().map(|(_, i, th)| {
        if *th {
            Some((None, Rw::default()))
        } else {
            class(i)
        }
    }));
    let mut runs = Vec::new();
    let mut k = 0;
    while k < n {
        if cls[k].is_none() {
            k += 1;
            continue;
        }
        let start = k;
        let (mut g_rf, mut g_w) = (0u16, 0u16);
        let mut dbl = None;
        let (mut defs, mut last) = (0, start);
        let mut j = start;
        while j < n {
            let Some((chk, rw)) = cls[j] else { break };
            let rf = g_rf | (rw.g_r & !g_w);
            if rw.g_w & rf != 0 {
                break;
            }
            if let (Some(a), Some(b)) = (chk, dbl)
                && a != b
            {
                break;
            }
            g_rf = rf;
            g_w |= rw.g_w;
            if let Some(a) = chk {
                dbl = Some(a);
                defs += 1;
                last = j;
            }
            j += 1;
        }
        if defs >= 2 {
            let (mut lo_rf, mut hi_rf, mut lo_w, mut hi_w) = (0u16, 0u16, 0u16, 0u16);
            let (mut save_lo, mut save_hi) = (0u16, 0u16);
            for c in &cls[start..=last] {
                let rw = c.expect("classified").1;
                lo_rf |= rw.lo_r & !lo_w;
                hi_rf |= rw.hi_r & !hi_w;
                save_lo |= rw.lo_w & lo_rf;
                save_hi |= rw.hi_w & hi_rf;
                lo_w |= rw.lo_w;
                hi_w |= rw.hi_w;
            }
            // A save (a 16-byte store per register half, at the run's start) costs about what a
            // check does: a run takes no more than one per two checked operations (snipbench's
            // MULPS/ADDPS pairs: 2 saves for 4 operations were 4 % slower than per-operation
            // checks, x86-emulator.md 10.39). VMMATE_X86_NAN_DEFER_SAVES=<n>: at most n.
            let saves = save_lo.count_ones() + save_hi.count_ones();
            if saves > max_saves() || defs <= 2 * saves as usize {
                k = last + 1;
                continue;
            }
            runs.push(RunPlan {
                k0: start,
                k1: last + 1,
                dbl: dbl.expect("checked operations"),
                save_lo,
                save_hi,
                hi_w,
            });
            k = last + 1;
        } else {
            // (from the instruction that cut it: one that conflicts with itself starts none)
            k = j.max(start + 1);
        }
    }
    runs
}

/// `VMMATE_X86_NAN_DEFER_SAVES`: it changes emitted code, so the persistent cache's key holds it
/// (tc.rs `codegen_key`).
pub(in crate::jit) fn max_saves() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VMMATE_X86_NAN_DEFER_SAVES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u32::MAX)
    })
}

/// The translation state a run's two passes start from and must end in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct TrState {
    known: Option<(u64, u8)>,
    nzcv: Option<u64>,
    nz_cur: Option<u64>,
    elide: bool,
    mmx_run: bool,
    mmx_se: u16,
    hi_zero: u16,
    yc: YCache,
    xeq: [u8; 16],
    gpr_alias: [(u8, u8); 16],
    fop_stale: bool,
}

/// An instruction of a run, as the main loop translated it: (address, instruction, threaded
/// jump, live flags after it, lazy-flags store elided).
type RunInst = (u64, Inst, bool, u64, bool);

/// The run whose first pass is being translated.
pub(super) struct Live {
    plan: RunPlan,
    s0: TrState,
    /// The accumulator holds a result (its first FMAX is emitted).
    pub(super) acc: bool,
    /// `Config::nan_acc2`: two accumulators, and whether the next result goes to [`ACC2`].
    two: bool,
    next: bool,
    /// Code position after that first FMAX.
    region: usize,
    /// Fault exits recorded by the run's instructions after that (by index in `Tr::faults`).
    pub(super) faults: Vec<usize>,
    insts: Vec<RunInst>,
}

/// A run whose first pass is translated.
pub(super) struct Done {
    plan: RunPlan,
    s0: TrState,
    s1: TrState,
    /// The B.VS of the check, and where the first pass goes on after it.
    bvs: usize,
    join: usize,
    /// The first pass's code after the accumulator's first FMAX (to the check), and the
    /// fault exits recorded there.
    region: (usize, usize),
    faults: Vec<usize>,
    insts: Vec<RunInst>,
    two: bool,
    /// The rollback (emitted by [`Tr::run_replays`]).
    stub: usize,
}

impl Done {
    /// True when the run's replay path rejoins the main body at or after byte offset `byte_off`.
    pub(super) fn joins_at_or_after(&self, byte_off: usize) -> bool {
        self.join >= byte_off
    }
}

/// The last word of a block's code with runs: a UDF (never executed) after the run table.
const TABLE_MAGIC: u32 = 0x0000_0d3f;
/// A run table row's kind bit: the run has two accumulators (`Config::nan_acc2`).
const TABLE_TWO: u32 = 4;

fn has_nan(acc: u128, dbl: bool) -> bool {
    if dbl {
        (0..2).any(|k| (acc >> (64 * k)) as u64 & !(1 << 63) > 0x7ff0_0000_0000_0000)
    } else {
        (0..4).any(|k| (acc >> (32 * k)) as u32 & 0x7fff_ffff > 0x7f80_0000)
    }
}

/// A host fault at byte `off` of a block's code (`word(k)`: its k-th word of `nwords`): the
/// offset of the rollback when `off` is in a run's first pass after its accumulator took a
/// result and `acc` (the accumulators' values) has a NaN lane. The table, from the code's end:
/// the magic word, the number of runs, and per run (start, end, rollback, kind) words, the kind
/// bit 0 double and bit 2 [`TABLE_TWO`] (`Config::nan_acc2`: `acc[1]` is the run's second
/// accumulator, else only `acc[0]` is read); a screened x87 run (translate/x87run.rs) has
/// `x87run::TABLE_KIND` and always rolls back.
pub(crate) fn rollback_for(
    word: impl Fn(usize) -> u32,
    nwords: usize,
    off: u32,
    acc: [u128; 2],
) -> Option<u32> {
    if nwords < 2 || word(nwords - 1) != TABLE_MAGIC {
        return None;
    }
    let n = word(nwords - 2) as usize;
    if n == 0 || 4 * n + 2 > nwords {
        return None;
    }
    let base = nwords - 2 - 4 * n;
    // (offsets into the code before the table only: a damaged or misread table never sends
    // the faulting thread past the block's code)
    let code_end = 4 * base as u64;
    (0..n).find_map(|r| {
        let w = |k: usize| word(base + 4 * r + k);
        let (lo, hi, stub) = (w(0), w(1), w(2));
        (hi as u64 <= code_end
            && (stub as u64) < code_end
            && stub % 4 == 0
            && (lo..hi).contains(&off)
            && (w(3) == super::x87run::TABLE_KIND
                || (w(3) & !(1 | TABLE_TWO) == 0
                    && (has_nan(acc[0], w(3) & 1 != 0)
                        || (w(3) & TABLE_TWO != 0 && has_nan(acc[1], w(3) & 1 != 0))))))
        .then_some(stub)
    })
}

fn bits(m: u16) -> impl Iterator<Item = u8> {
    (0..16u8).filter(move |n| m & 1 << n != 0)
}

impl Tr<'_> {
    pub(super) fn tr_state(&self) -> TrState {
        TrState {
            known: self.known,
            nzcv: self.nzcv,
            nz_cur: self.nz_cur,
            elide: self.elide,
            mmx_run: self.mmx_run,
            mmx_se: self.mmx_se,
            hi_zero: self.hi_zero,
            yc: self.yc,
            xeq: self.xeq,
            gpr_alias: self.gpr_alias,
            fop_stale: self.fop_stale,
        }
    }

    pub(super) fn set_tr_state(&mut self, s: &TrState) {
        self.known = s.known;
        self.nzcv = s.nzcv;
        self.nz_cur = s.nz_cur;
        self.elide = s.elide;
        self.mmx_run = s.mmx_run;
        self.mmx_se = s.mmx_se;
        self.hi_zero = s.hi_zero;
        self.yc = s.yc;
        self.xeq = s.xeq;
        self.gpr_alias = s.gpr_alias;
        self.fop_stale = s.fop_stale;
    }

    /// Before instruction `k` (and before its NZCV hand-over): a run that starts here begins.
    /// Pending x87 tails go out first (none is emitted inside a first pass: its code is the
    /// run's alone, for the fault handler's table); the accumulator leaves the pool; the
    /// registers the rollback restores are saved (all of them here, so a rollback from any
    /// point of the first pass finds them); the state both passes start from is kept.
    pub(super) fn run_begin(&mut self, k: usize) {
        if self.defer.is_some() || self.runs.get(self.next_run).is_none_or(|r| r.k0 != k) {
            return;
        }
        let plan = self.runs[self.next_run].clone();
        self.next_run += 1;
        // (AVXQ_DEFER: a run may begin on an instruction that keeps upper halves unstored; it
        // takes ACC and its passes start from the state)
        self.yflush();
        if !self.x87_tail.is_empty() {
            self.x87_tails(true);
        }
        // (Config::mmxv: the passes reload only YMM copies, and a run makes no MMX ones)
        self.yc.drop_mm();
        let two = self.cfg.nan_acc2;
        self.yc.reserve_acc(two);
        for n in bits(plan.save_lo) {
            self.a.vstr(
                16,
                n as V,
                a64::SP,
                super::super::FRAME_SAVE + 16 * n as u32,
            );
        }
        for n in bits(plan.save_hi) {
            let to = super::super::FRAME_SAVE + 256 + 16 * n as u32;
            match self.yc.holder(n) {
                Some(v) => self.a.vstr(16, v, a64::SP, to),
                None => {
                    let tmp = if self.cfg.vra { VT } else { 18 };
                    self.a.vldr(16, tmp, ST, hi_off(n));
                    self.a.vstr(16, tmp, a64::SP, to);
                }
            }
        }
        self.defer = Some(Live {
            plan,
            s0: self.tr_state(),
            acc: false,
            two,
            next: false,
            region: 0,
            faults: Vec::new(),
            insts: Vec::new(),
        });
    }

    /// After instruction `k` of the main loop (`e`; its code from word `w0`): kept for the second
    /// pass; the run ends after its last instruction.
    pub(super) fn run_note(&mut self, k: usize, e: RunInst, w0: usize) {
        let Some(l) = &mut self.defer else { return };
        l.insts.push(e);
        let end = l.plan.k1;
        if !e.2 && avx::calls_out(&self.a.code, &self.relocs, w0) {
            self.defer_failed = true;
        }
        if k + 1 == end {
            self.run_end();
        }
    }

    /// The first pass's result into the accumulator (`v`, and `w`: a 256-bit operation's
    /// upper lanes): false outside a run (or for the other precision), where the caller checks
    /// it at once.
    pub(super) fn defer_acc(&mut self, dbl: bool, v: V, w: Option<V>) -> bool {
        if self.pool_exhausted.is_some() {
            return true;
        }
        let Some(l) = &mut self.defer else {
            return false;
        };
        if l.plan.dbl != dbl {
            return false;
        }
        // a lane of an accumulator that holds a NaN keeps it, the others take the result
        // (FCMEQ + BIT, s18/d18 clobbered; not FMAX, which on a thread in the x86-64
        // compatibility mode returns the second operand when either is a NaN and raises IOC
        // for a quiet one: nanprobe). Under Config::nan_acc2 the run's first checked
        // operation writes both accumulators and the later ones alternate between them.
        if !l.acc {
            match w {
                None => self.a.vmov(ACC, v),
                Some(w) => {
                    self.a.fcmeq_v(dbl, ACC, v, v);
                    self.a.bsl(ACC, w, v);
                }
            }
            if l.two {
                // (both accumulators hold a result from here on: the fault handler reads both)
                self.a.vmov(ACC2, ACC);
            }
            l.acc = true;
            l.next = true;
            l.region = self.a.pos();
            return true;
        }
        let acc = if l.two && l.next { ACC2 } else { ACC };
        l.next ^= l.two;
        let tmp = if self.cfg.vra {
            assert!(v != VB && w != Some(VB));
            VB
        } else {
            18
        };
        for x in std::iter::once(v).chain(w) {
            self.a.fcmeq_v(dbl, tmp, acc, acc);
            self.a.bit(acc, x, tmp);
        }
        true
    }

    /// A NaN lane in the accumulator (either of the two when `two`): the condition that holds
    /// then ([`Asm::nan_lanes`]), v18 (or VB under `Config::vra`) clobbered. Two are folded first
    /// like [`Self::defer_acc`] does (ACC's NaN lanes, ACC2's others: FCMEQ + BSL, never FMAX).
    fn acc_nan(&mut self, dbl: bool, two: bool) -> Cond {
        let tmp = if self.cfg.vra { VB } else { 18 };
        let acc = if two {
            self.a.fcmeq_v(dbl, tmp, ACC, ACC);
            self.a.bsl(tmp, ACC2, ACC);
            tmp
        } else {
            ACC
        };
        self.a.nan_lanes(self.cfg.afp, dbl, tmp, acc)
    }

    /// After a run's last instruction: the check (to the rollback), the accumulator back in
    /// the pool.
    fn run_end(&mut self) {
        let Some(l) = self.defer.take() else { return };
        let s1 = self.tr_state();
        // (the check changes NZCV: nothing may hand flags over it)
        if !l.acc || self.nzcv.is_some() {
            self.defer_failed = true;
        }
        let region_end = self.a.pos();
        let c = self.acc_nan(l.plan.dbl, l.two);
        let bvs = self.a.bcond_fwd(c);
        let join = self.a.pos();
        self.yc.release_acc(l.two);
        self.deferred.push(Done {
            plan: l.plan,
            s0: l.s0,
            s1,
            bvs,
            join,
            region: (if l.acc { l.region } else { region_end }, region_end),
            faults: l.faults,
            insts: l.insts,
            two: l.two,
            stub: 0,
        });
    }

    /// (`finish`) Each run's rollback and second pass, out of line.
    pub(super) fn run_replays(&mut self) {
        let mut done = std::mem::take(&mut self.deferred);
        for r in done.iter_mut() {
            let stub = self.a.pos();
            self.a.fix_bcond(r.bvs, stub);
            r.stub = stub;
            let p = &r.plan;
            for n in bits(p.save_lo) {
                self.a.vldr(
                    16,
                    n as V,
                    a64::SP,
                    super::super::FRAME_SAVE + 16 * n as u32,
                );
            }
            for n in bits(p.save_hi) {
                let tmp = if self.cfg.vra { VT } else { 18 };
                self.a.vldr(
                    16,
                    tmp,
                    a64::SP,
                    super::super::FRAME_SAVE + 256 + 16 * n as u32,
                );
                self.a.vstr(16, tmp, ST, hi_off(n));
            }
            // upper halves the first pass wrote that the translation takes as zero at the run's
            // start (it may skip storing zero there again): zero again
            let zero = p.hi_w & r.s0.hi_zero & !p.save_hi;
            for n in bits(zero) {
                self.a.str_uoff(8, 31, ST, hi_off(n));
                self.a.str_uoff(8, 31, ST, hi_off(n) + 8);
            }
            // the pool's copies at the run's start, from an upper half the state holds as it was
            // then (one written first in the run is not read before its write: no copy needed)
            let ok = !p.hi_w | p.save_hi | zero;
            for (v, held) in r.s0.yc.holders() {
                let h = held & ok;
                if h != 0 {
                    self.a.vldr(16, v, ST, hi_off(h.trailing_zeros() as u8));
                }
            }
            #[cfg(debug_assertions)]
            if self.cfg.vra {
                let allowed = r.s0.yc.live_phys_mask();
                let pool_mask = 0x3fffu32 << 18;
                for (wi, &w) in self.a.code.iter().enumerate().skip(stub / 4) {
                    let hit = super::super::statemap::effects(w).v & pool_mask & !allowed;
                    assert_eq!(
                        hit, 0,
                        "VRA debug guard: run_replays rollback word {wi} ({w:#010x}) clobbered \
                         pool regs {hit:#010x} outside s0 live mask {allowed:#010x}"
                    );
                }
            }
            self.set_tr_state(&r.s0);
            for &(a, ref i, threaded, live, elide) in &r.insts {
                self.nz_cur = self.nzcv.take();
                if threaded {
                    self.nzcv = self.nz_cur;
                    continue;
                }
                self.one(a, i, live, elide);
                if self.pool_exhausted.is_some() {
                    break;
                }
            }
            if self.pool_exhausted.is_some() {
                break;
            }
            if self.tr_state() != r.s1 {
                self.defer_failed = true;
            }
            if super::counted() {
                DEFER_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let from = self.a.pos();
            self.a.b(from, r.join);
        }
        self.deferred = done;
    }

    /// (`finish`) Fault exit `j`: when recorded in a run's first pass after its accumulator
    /// took a result, a NaN there takes the rollback instead.
    pub(super) fn run_fault_check(&mut self, j: usize) {
        let Some((dbl, two, stub)) = self
            .deferred
            .iter()
            .find(|r| r.faults.contains(&j))
            .map(|r| (r.plan.dbl, r.two, r.stub))
        else {
            return;
        };
        let c = self.acc_nan(dbl, two);
        let from = self.a.pos();
        self.a.bcond(c, from, stub);
    }

    /// (`finish`, last) The runs' table for [`rollback_for`].
    pub(super) fn run_table(&mut self) {
        if self.deferred.is_empty() && self.x87_scr_done.is_empty() && self.x87_f64_done.is_empty()
        {
            return;
        }
        let rows: Vec<[u32; 4]> = self
            .deferred
            .iter()
            .map(|r| {
                [
                    r.region.0 as u32,
                    r.region.1 as u32,
                    r.stub as u32,
                    r.plan.dbl as u32 | if r.two { TABLE_TWO } else { 0 },
                ]
            })
            .chain(self.x87_scr_done.iter().map(|r| r.row()))
            .chain(self.x87_f64_done.iter().flat_map(|r| r.rows()))
            .collect();
        for w in rows.iter().flatten() {
            self.a.e(*w);
        }
        self.a.e(rows.len() as u32);
        self.a.e(TABLE_MAGIC);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nan_lanes() {
        assert!(has_nan(0x7fc0_0000, false));
        assert!(has_nan(0xffc0_0000u128 << 96, false));
        assert!(!has_nan(0x7f80_0000_ff80_0000, false));
        assert!(has_nan(0xfff8_0000_0000_0000u128 << 64, true));
        assert!(!has_nan(0x7ff0_0000_0000_0000, true));
        // (a single NaN's bits in a double lane are no double NaN)
        assert!(!has_nan(0x7fc0_0000, true));
    }

    #[test]
    fn table_lookup() {
        let mut code = vec![0xd503_201fu32; 10];
        code.extend([8, 20, 32, 0, 1, TABLE_MAGIC]);
        let n = code.len();
        let w = |k: usize| code[k];
        assert_eq!(rollback_for(w, n, 8, [0x7fc0_0000, 0]), Some(32));
        assert_eq!(rollback_for(w, n, 19, [0x7fc0_0000, 0]), Some(32));
        assert_eq!(rollback_for(w, n, 20, [0x7fc0_0000, 0]), None);
        assert_eq!(rollback_for(w, n, 4, [0x7fc0_0000, 0]), None);
        assert_eq!(rollback_for(w, n, 8, [0x3f80_0000, 0]), None);
        assert_eq!(rollback_for(|_| 0xd503_201f, 8, 8, [0x7fc0_0000, 0]), None);
        // a table whose offsets leave the code (the table starts at byte 40) is ignored
        let bad = |run: [u32; 4]| {
            let mut c = vec![0xd503_201fu32; 10];
            c.extend(run);
            c.extend([1, TABLE_MAGIC]);
            let n = c.len();
            rollback_for(|k| c[k], n, 8, [0x7fc0_0000, 0])
        };
        assert_eq!(bad([8, 20, 40, 0]), None); // stub at the table
        assert_eq!(bad([8, 20, 0x4000_0000, 0]), None);
        assert_eq!(bad([8, 44, 32, 0]), None); // run ends past the code
        assert_eq!(bad([8, 20, 30, 0]), None); // misaligned stub
        assert_eq!(bad([8, 40, 36, 0]), Some(36));
        // Config::nan_acc2: a two-accumulator run reads the second one too; a one-accumulator
        // run never does (that register then holds anything), and an unknown kind never rolls back
        let two = |kind: u32, acc: [u128; 2]| {
            let mut c = vec![0xd503_201fu32; 10];
            c.extend([8, 20, 32, kind, 1, TABLE_MAGIC]);
            let n = c.len();
            rollback_for(|k| c[k], n, 8, acc)
        };
        assert_eq!(two(TABLE_TWO, [0x3f80_0000, 0x7fc0_0000]), Some(32));
        assert_eq!(two(TABLE_TWO, [0x7fc0_0000, 0x3f80_0000]), Some(32));
        assert_eq!(two(TABLE_TWO, [0x3f80_0000, 0x3f80_0000]), None);
        assert_eq!(two(0, [0x3f80_0000, 0x7fc0_0000]), None);
        assert_eq!(
            two(1 | TABLE_TWO, [0, 0xfff8_0000_0000_0000u128 << 64]),
            Some(32)
        );
        assert_eq!(two(1 | TABLE_TWO, [0, 0x7fc0_0000]), None);
        assert_eq!(two(8, [0x7fc0_0000, 0x7fc0_0000]), None);
    }

    fn inst(src: &str) -> Vec<(u64, Inst, bool)> {
        let obj = crate::testkit::assemble(&format!(".globl _t\n_t:\n{src}\n")).expect("asm");
        let code = obj.func("t");
        let mut v = Vec::new();
        let mut at = 0;
        while at < code.len() {
            let i = crate::decode::decode_mode(&code[at..], at as u64, false).expect("decode");
            v.push((at as u64, i, false));
            at += i.len as usize;
        }
        v
    }

    fn spans(src: &str) -> Vec<(usize, usize, u16, u16)> {
        plan(&inst(src), &mut Vec::new())
            .iter()
            .map(|r| (r.k0, r.k1, r.save_lo, r.save_hi))
            .collect()
    }

    #[test]
    fn runs_are_planned() {
        // the slab test: loads first, inputs only read, nothing to save
        assert_eq!(
            spans(
                "vmovaps (%rsi),%ymm2\nvsubps %ymm8,%ymm2,%ymm2\nvmulps %ymm2,%ymm6,%ymm2\n\
                 vmovaps 32(%rsi),%ymm3\nvsubps %ymm7,%ymm3,%ymm3\nvmulps %ymm3,%ymm11,%ymm3\n\
                 vminps %ymm3,%ymm2,%ymm4\nvmovmskps %ymm2,%edx"
            ),
            vec![(0, 6, 0, 0)]
        );
        // an accumulator read before its write is saved (both halves), when the run has more
        // than two checked operations per save
        assert_eq!(
            spans(
                "vmulps %ymm1,%ymm12,%ymm1\nvaddps %ymm2,%ymm3,%ymm4\nvaddps %ymm4,%ymm4,%ymm5\n\
                 vmulps %ymm5,%ymm5,%ymm6\nvsubps %ymm6,%ymm6,%ymm7"
            ),
            vec![(0, 5, 2, 2)]
        );
        assert_eq!(
            spans("vmulps %ymm1,%ymm12,%ymm1\nvaddps %ymm2,%ymm3,%ymm4"),
            vec![]
        );
        // legacy SSE reads its destination: two saves for two operations is no run
        assert_eq!(
            spans("addps %xmm1,%xmm0\nmulps %xmm2,%xmm3\nmovaps %xmm0,(%rdi)\naddps %xmm1,%xmm0"),
            vec![]
        );
        // general registers written before they are read stay in the run; one read in the
        // run and then written cuts it
        assert_eq!(
            spans(
                "mov (%rsp),%rdx\nmovss (%rdx),%xmm0\nmulss %xmm1,%xmm0\naddss %xmm1,%xmm0\n\
                 mov 8(%rsp),%rdx\nmovss (%rdx),%xmm2\nmulss %xmm1,%xmm2\naddss %xmm1,%xmm2"
            ),
            vec![(0, 8, 0, 0)]
        );
        assert_eq!(
            spans(
                "movss (%rdx),%xmm0\nmulss %xmm1,%xmm0\naddss %xmm1,%xmm0\nmov 8(%rsp),%rdx\n\
                 movss (%rdx),%xmm2\nmulss %xmm1,%xmm2\naddss %xmm1,%xmm2\nlea 8(%rax),%rax\n\
                 lea 8(%rax),%rax"
            ),
            vec![(0, 3, 0, 0), (3, 7, 0, 0)]
        );
        // precision changes cut runs; a store ends one
        assert_eq!(
            spans(
                "addps %xmm1,%xmm0\nsqrtpd %xmm1,%xmm2\nsqrtpd %xmm2,%xmm3\nmovaps %xmm3,(%rdi)\n\
                 sqrtps %xmm3,%xmm4\nsqrtps %xmm4,%xmm5"
            ),
            vec![(1, 3, 0, 0), (4, 6, 0, 0)]
        );
    }
}
