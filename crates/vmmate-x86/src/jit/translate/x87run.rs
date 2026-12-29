//! x87 special-operand screens checked once per run (`Config::x87_screen_run`, x86-emulator.md
//! 10.45).
//!
//! A *run* is a stretch of adjacent x87 instructions that change nothing but x87 state (the
//! register stack, TOP, the tags, the control/status word), with at least two arithmetic
//! operations ([`plan`]). It is translated twice:
//! - first pass: the arithmetic fast paths without their special-operand, tiny-result and
//!   overflow screens. The host computes what those screens test: the operation and its
//!   error-free transform (TwoSum, the FMA residual) raise FPSR's cumulative IOC (an infinite or
//!   invalid operand), DZC, OFC or UFC (a tiny inexact result or residual, where the double
//!   leaves x87's extended exponent range), and the exactness test FCMPE raises IOC for a NaN
//!   residual (a NaN operand). FPSR, which holds none of those flags at the run's start (else
//!   the run goes to its second pass at once), is tested once at its end.
//! - on a flag, any slow path (the helper), a guest-fault exit or a host fault inside the first
//!   pass: the rollback puts back the snapshot taken at the run's start (the stack, TOP, tags,
//!   control/status word, no kept 80-bit value, FPSR) and runs the second pass, the same
//!   instructions translated per op as without the switch, which joins the first pass after
//!   its check. A run starting with a kept 80-bit value, under 64-bit precision or with PE
//!   unmasked goes to the second pass at once too.
//! - runs write neither guest memory nor general registers, so the snapshot is all a rollback
//!   restores; memory operands read again see a later but valid state (as defer.rs).

use super::*;
use std::sync::atomic::AtomicU64;

/// Screened x87 runs translated (both passes; in blocks that kept them).
pub static X87_SCREEN_RUNS: AtomicU64 = AtomicU64::new(0);
/// Rollbacks to a second pass taken (counted by the stubs, `HostSlot::X87ScreenRollbacks`).
pub static X87_SCREEN_ROLLBACKS: AtomicU64 = AtomicU64::new(0);
/// Runs sent to their second pass at entry because MXCSR already held IE/ZE/OE/UE (counted by
/// the stubs, `HostSlot::X87ScreenSkips`).
pub static X87_SCREEN_SKIPS: AtomicU64 = AtomicU64::new(0);
/// Blocks translated again without screened runs because one did not hold (should stay 0).
pub static X87_SCREEN_RETRIES: AtomicU64 = AtomicU64::new(0);

/// The snapshot in the enter frame: X87 ST[0..8], TOP and TAGS (72 bytes), the control/status
/// word at +72, FPSR at +80.
const SNAP: u32 = super::super::FRAME_X87;
const SNAP_CW: u32 = SNAP + 72;
const SNAP_FPSR: u32 = SNAP + 80;
/// FPSR's IOC, DZC, OFC, UFC.
const FLAGS: u64 = 0xf;
/// Instructions per run at most: a first pass's tails are emitted after it, within TBZ/TBNZ's
/// 32 KB of its instructions (`TAIL_MAX` bounds each tail at 1.5 KB).
const MAX_RUN: usize = 12;
/// The run table's kind word for these runs (defer.rs `rollback_for`: always rolled back).
pub(super) const TABLE_KIND: u32 = 2;

/// The runs of `insts` as (first, end) instruction indexes.
pub(super) fn plan(insts: &[(u64, Inst, bool)]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut k = 0;
    while k < insts.len() {
        let mut j = k;
        let mut arith = 0;
        while j - k < MAX_RUN
            && let Some((_, i, false)) = insts.get(j)
        {
            let Op::X87(code) = i.op else { break };
            let Some(a) = x87::screenable(code, i) else {
                break;
            };
            arith += a as usize;
            j += 1;
        }
        if arith >= 2 {
            runs.push((k, j));
        }
        k = j.max(k + 1);
    }
    runs
}

/// An instruction of a run as the main loop translated it (address, instruction, live flags
/// after it, lazy-flags store elided) and its `Tr::x87_c1_dead`.
type RunInst = (u64, Inst, u64, bool, bool);

/// The run whose first pass is being translated.
pub(super) struct Live {
    end: usize,
    /// The entry's branches to the second pass (TBZ/TBNZ and CBNZ).
    second: Vec<usize>,
    /// The entry's branch for preset MXCSR flags (to the counted skip).
    skip: usize,
    region: usize,
    faults: usize,
    helpers: usize,
    s0: defer::TrState,
    insts: Vec<RunInst>,
}

/// A run whose first pass is translated.
pub(super) struct Done {
    second: Vec<usize>,
    skip: usize,
    /// The end check's CBNZ, and where the first pass goes on after it.
    check: usize,
    join: usize,
    region: (usize, usize),
    s0: defer::TrState,
    s1: defer::TrState,
    insts: Vec<RunInst>,
    /// The rollback (emitted by [`Tr::x87_run_replays`]).
    stub: usize,
}

impl Done {
    /// True when the run's replay path rejoins the main body at or after byte offset `byte_off`.
    pub(super) fn joins_at_or_after(&self, byte_off: usize) -> bool {
        self.join >= byte_off
    }

    /// The run's row of the block's run table (defer.rs `run_table`).
    pub(super) fn row(&self) -> [u32; 4] {
        [
            self.region.0 as u32,
            self.region.1 as u32,
            self.stub as u32,
            TABLE_KIND,
        ]
    }
}

impl Tr<'_> {
    /// Before instruction `k` (after its zone switch and pending tails): a run that starts here
    /// begins: the snapshot, FPSR saved and cleared.
    pub(super) fn x87_run_begin(&mut self, k: usize) {
        while self
            .x87_runs
            .get(self.x87_next_run)
            .is_some_and(|r| r.0 < k)
        {
            self.x87_next_run += 1;
        }
        if self.x87_scr.is_some()
            || self.defer.is_some()
            || self
                .x87_runs
                .get(self.x87_next_run)
                .is_none_or(|r| r.0 != k)
        {
            return;
        }
        let end = self.x87_runs[self.x87_next_run].1;
        self.x87_next_run += 1;
        if !self.x87_tail.is_empty() {
            self.x87_tails(true);
        }
        // the second pass at once: a kept 80-bit value; 64-bit precision (or the reserved 01) or
        // PE unmasked, whose inexact results take the slow path (a rollback in a first pass);
        // IE/ZE/OE/UE already set in MXCSR (FPSR), which the check could not tell from the
        // first pass's own
        let mut second = Vec::new();
        self.a
            .ldr_uoff(4, X17, ST, off::X87 + crate::x87::x87off::EXACT_MASK);
        second.push(self.a.cbz_fwd(false, true, X17));
        // (CBNZ: the second pass is at the block's end, beyond TBZ's reach)
        self.a.ldr_uoff(4, X17, ST, off::X87_CW_SW);
        assert!(self.a.and_imm(false, X16, X17, 0x100));
        assert!(self.a.eor_imm(false, X17, X17, 0x20));
        assert!(self.a.and_imm(false, X17, X17, 0x20));
        self.a.orr(false, X17, X17, X16);
        second.push(self.a.cbz_fwd(false, true, X17));
        self.a.mrs_fpsr(X16);
        assert!(self.a.and_imm(false, X17, X16, FLAGS));
        let skip = self.a.cbz_fwd(false, true, X17);
        self.a.str_uoff(8, X16, a64::SP, SNAP_FPSR);
        const _: () = assert!(off::X87.is_multiple_of(16) && off::X87 + 32 <= 1008);
        const _: () = assert!(SNAP.is_multiple_of(16) && SNAP + 32 <= 1008);
        self.a.ldp_q(18, 19, ST, off::X87 as i32);
        self.a.ldp_q(20, 21, ST, off::X87 as i32 + 32);
        self.a.stp_q(18, 19, a64::SP, SNAP as i32);
        self.a.stp_q(20, 21, a64::SP, SNAP as i32 + 32);
        self.a.ldr_uoff(8, X17, ST, off::X87 + 64);
        self.a.str_uoff(8, X17, a64::SP, SNAP + 64);
        self.a.ldr_uoff(4, X17, ST, off::X87_CW_SW);
        self.a.str_uoff(4, X17, a64::SP, SNAP_CW);
        self.x87_done = usize::MAX;
        self.x87_scr = Some(Live {
            end,
            second,
            skip,
            region: self.a.pos(),
            faults: self.faults.len(),
            helpers: self.nhelpers,
            s0: self.tr_state(),
            insts: Vec::new(),
        });
    }

    /// After instruction `k` of the main loop (`e`): kept for the second pass; the run ends
    /// after its last instruction.
    pub(super) fn x87_run_note(&mut self, k: usize, e: RunInst) {
        let Some(l) = &mut self.x87_scr else { return };
        l.insts.push(e);
        if k + 1 == l.end {
            self.x87_run_end();
        }
    }

    /// After a run's last instruction: the check (to the rollback; FPSR held none of its flags
    /// at the run's start, so on success it is MXCSR's flags with the run's IXC, as per op),
    /// the first pass's tails (their slow paths roll back).
    fn x87_run_end(&mut self) {
        let Some(l) = self.x87_scr.take() else { return };
        // (a helper call or other fault exit in a first pass: the block again without runs)
        if self.nhelpers != l.helpers || self.faults.len() != l.faults {
            self.x87_scr_failed = true;
        }
        let s1 = self.tr_state();
        let region_end = self.a.pos();
        self.a.mrs_fpsr(X17);
        assert!(self.a.and_imm(false, X16, X17, FLAGS));
        let check = self.a.cbz_fwd(false, true, X16);
        let join = self.a.pos();
        self.x87_done = usize::MAX;
        self.x87_scr_done.push(Done {
            second: l.second,
            skip: l.skip,
            check,
            join,
            region: (l.region, region_end),
            s0: l.s0,
            s1,
            insts: l.insts,
            stub: 0,
        });
        if !self.x87_tail.is_empty() {
            self.x87_tails(true);
        }
    }

    /// (`finish`, first) Each run's rollback and second pass, out of line.
    pub(super) fn x87_run_replays(&mut self) {
        let mut done = std::mem::take(&mut self.x87_scr_done);
        let slow = std::mem::take(&mut self.x87_scr_slow);
        for (index, r) in done.iter_mut().enumerate() {
            let skip = self.a.pos();
            self.a.fix_bcond(r.skip, skip);
            self.host_addr(X16, super::HostSlot::X87ScreenSkips);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, X16);
            let to_second = self.a.pos();
            self.a.e(0x1400_0000);
            let stub = self.a.pos();
            self.a.fix_bcond(r.check, stub);
            for &(p, _) in slow.iter().filter(|s| s.1 == index) {
                self.a.patch(p, a64::b_word(p, stub));
            }
            r.stub = stub;
            self.host_addr(X16, super::HostSlot::X87ScreenRollbacks);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, X16);
            self.a.ldp_q(18, 19, a64::SP, SNAP as i32);
            self.a.ldp_q(20, 21, a64::SP, SNAP as i32 + 32);
            self.a.stp_q(18, 19, ST, off::X87 as i32);
            self.a.stp_q(20, 21, ST, off::X87 as i32 + 32);
            self.a.ldr_uoff(8, X17, a64::SP, SNAP + 64);
            self.a.str_uoff(8, X17, ST, off::X87 + 64);
            self.a.ldr_uoff(4, X17, a64::SP, SNAP_CW);
            self.a.str_uoff(4, X17, ST, off::X87_CW_SW);
            self.a
                .str_uoff(4, ZR, ST, off::X87 + crate::x87::x87off::EXACT_MASK);
            self.a.ldr_uoff(8, X17, a64::SP, SNAP_FPSR);
            self.a.msr_fpsr(X17);
            let second = self.a.pos();
            for &p in &r.second {
                self.a.fix_bcond(p, second);
            }
            self.a.patch(to_second, a64::b_word(to_second, second));
            self.set_tr_state(&r.s0);
            self.x87_done = usize::MAX;
            self.x87_vc = 0;
            self.x87_off = 0;
            self.x87_top_stale = false;
            for &(a, ref i, live, elide, c1_dead) in &r.insts {
                self.nz_cur = self.nzcv.take();
                self.x87_c1_dead = c1_dead;
                self.one(a, i, live, elide);
            }
            if self.tr_state() != r.s1 {
                self.x87_scr_failed = true;
            }
            let from = self.a.pos();
            self.a.b(from, r.join);
            // (its tails next to it: the TBZ/TBNZ reach)
            self.x87_tails(false);
        }
        self.x87_scr_done = done;
    }
}
