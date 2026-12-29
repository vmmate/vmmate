//! x87 at 24- and 53-bit precision as doubles, exactly (`Config::x87_f64`,
//! docs/designs/x86-x87-f64.md).
//!
//! A *run* of adjacent x87 instructions (loads, constants, register moves, FXCH, FCHS/FABS, the
//! arithmetic in all its forms, FSQRT, FCOM/FUCOM and an optional last FST/FSTP m32/m64, at least
//! two arithmetic operations) is translated first as plain double code, inline before the run's
//! per-op translation, which stays exactly what it is without the switch:
//! - entry guard: all exceptions masked, RC nearest, PC 24 or 53, no kept 80-bit value, FPSR
//!   without IOC/DZC/OFC/UFC, PE detectable (PC 53: SW.PE set or FPSR.IXC clear; PC 24: both
//!   set, so the FCVT to single raises no IXC the per-op code would not), the tags of the slots
//!   the run touches as its static stack simulation needs, the registers it reads first finite
//!   (and, at PC 24, 24-bit: the double-rounding theorem needs 24-bit operands). Otherwise the
//!   per-op code runs.
//! - body: the stack as a permutation of v24..v31 known at translation time; one host operation
//!   per x87 operation (PC 24: and FCVT s,d / d,s), memory operands through today's integer edge
//!   test (zero comes back, denormals, infinities and NaNs leave). C1 for the run's last
//!   instruction only, C0/C2/C3 for its last compare.
//! - end: one MRS FPSR; any of IOC/DZC/OFC/UFC (an operation whose double result differs from
//!   x87's: overflow, a tiny inexact result, an invalid operation, a zero divisor) rolls back.
//!   Then the optional store and the write-back (the last value of every slot written, TOP, tags,
//!   the status word with PE |= IXC). Nothing is written before the check, so the rollback only
//!   puts FPSR back and branches to the per-op code, which redoes the run from its start; a host
//!   page fault in the pass does the same through the block's run table.
//!
//! `Config::x87_static` (docs/designs/x86-x87-static.md, step 1) widens the runs: a store ends
//! none, so stores sit anywhere and move-only runs (a store and at least three instructions)
//! are kept; after a run's first store it holds moves and stores only. Each store is done in
//! place, after one FPSR check when an operation since the last check (its own FCVT included)
//! could have raised IOC/DZC/OFC/UFC. Before the first store every failure rolls back as above;
//! after it a failure *deoptimizes forward*: a cold stub writes the x87 state the pass has before
//! the failing instruction (the slots written so far, tags, TOP, the status word) and enters
//! that instruction's per-op code, which the main loop translates with nothing carried into it.
//! Host faults find those stubs through forward rows of the run table, ahead of the run's own.

use super::x87::{ArSrc, Kind, classify};
use super::*;
use crate::x87::x87off;
use std::sync::atomic::AtomicU64;

/// Runs translated with a double first pass (in blocks counted by the translator).
pub static X87_F64_RUNS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_count_joins`: x87 run passes that reached their join (the tests' proof that a
/// pass ran to its end).
pub static X87_F64_JOINS: AtomicU64 = AtomicU64::new(0);
/// Rollbacks from a first pass to the per-op code (counted by the stubs,
/// `HostSlot::X87F64Rollbacks`).
pub static X87_F64_ROLLBACKS: AtomicU64 = AtomicU64::new(0);
/// Runs sent to the per-op code at entry because MXCSR already held IE/ZE/OE/UE (counted by
/// the stubs, `HostSlot::X87F64Skips`; game code often keeps UE set, x86-emulator.md 10.45), or
/// (`Config::x87_neon_zone`) because its controls fail a zone-free run's entry check.
pub static X87_F64_SKIPS: AtomicU64 = AtomicU64::new(0);
/// Runs translated with a 64-bit-precision variant (`Config::x87_pc64`).
pub static X87_PC64_RUNS: AtomicU64 = AtomicU64::new(0);
/// Debug builds: 64-bit variants entered past their guard (`HostSlot::X87Pc64Entries`; the
/// tests' proof that the variant runs).
pub static X87_PC64_ENTRIES: AtomicU64 = AtomicU64::new(0);
/// Debug builds: `Config::x87_range`'s certified variants entered past their guard
/// (`HostSlot::X87RangeEntries`; the tests' proof that they run).
pub static X87_RANGE_ENTRIES: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_static`: runs translated that only it admits (a store before the last
/// instruction, or fewer than two arithmetic operations).
pub static X87_STATIC_RUNS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_static`: stores translated in place before a run's last instruction.
pub static X87_STATIC_STORES: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_static`: forward deoptimizations taken (counted by the stubs,
/// `HostSlot::X87StaticForwardDeopts`).
pub static X87_STATIC_FORWARD_DEOPTS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_static`: blocks translated again without double runs because an instruction a
/// forward deoptimization enters did not start in the translation state of its run's first
/// (should stay 0).
pub static X87_STATIC_RETRIES: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_static_arith`: slots whose value a store's state needed spilled to the ST array
/// because no free register was left (translated).
pub static X87_STATIC_SPILLS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_short`: runs translated that only it admits (fewer than two arithmetic
/// operations and no store: register moves, pops, loads and compares).
pub static X87_SHORT_RUNS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_g1`: runs translated with integer instructions inside.
pub static X87_G1_RUNS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_g1`: integer instructions inside translated runs.
pub static X87_G1_INTS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_g1`: blocks translated again without it because a run's integer code did
/// something a pass cannot hold (a fault exit, a helper or a call, a link slot) or its
/// translation state differed between the pass and the per-op code (should stay 0).
pub static X87_G1_RETRIES: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_neon`: Jccs translated inside runs as side exits.
pub static X87_NEON_JCC: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_neon`: FNSTSW AX/m16 translated inside runs.
pub static X87_NEON_FNSTSW: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_neon`: blocks translated again without it because a run holding a Jcc or
/// FNSTSW did not hold (its code or its translation state; should stay 0).
pub static X87_NEON_RETRIES: AtomicU64 = AtomicU64::new(0);
/// Debug builds: `Config::x87_neon`'s side exits taken (`HostSlot::X87NeonSideExits`).
pub static X87_NEON_SIDE_EXITS: AtomicU64 = AtomicU64::new(0);
/// `Config::x87_neon_zone`: runs translated to run their certified passes outside the x87 zone,
/// counted once per translation. Their entries that fail the entry check are
/// counted at run time in [`X87_F64_SKIPS`]; the ones that pass, in [`X87_NEON_ZONE_ENTRIES`].
pub static X87_NEON_ZONE_RUNS: AtomicU64 = AtomicU64::new(0);
/// Debug builds: `Config::x87_neon_zone`'s certified passes entered under the guest's FPCR
/// (`HostSlot::X87NeonZoneEntries`).
pub static X87_NEON_ZONE_ENTRIES: AtomicU64 = AtomicU64::new(0);
/// The reach in words of a run guard's TBZs (imm14: 1 << 13); a test lowers it to force the
/// fallback (`x87_static_tbz_fallback`).
#[doc(hidden)]
pub static X87_TBZ_REACH: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(1 << 13);

/// `Config::x87_pc64`: a value of a run under 64-bit precision. `Ex(w)`: the double is x87's
/// value, its significand at most `w` bits wide. `Tr(e)`: the double is the exact result
/// rounded to 53 bits (x87 holds it rounded to 64) and `P64_E[e]` its error-free residual
/// (TwoSum or the FMA residual), so the exact result is the double plus the residual.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Val {
    Ex(u8),
    Tr(usize),
}

/// The residuals' registers (v16..v18: scratch, FA's guard use is over before a pass).
const P64_E: [V; 3] = [16, 17, 18];

/// What the 64-bit variant emits for one instruction (`P64::step`).
#[derive(Default, Clone, Debug)]
struct P64Step {
    /// tracked operands an arithmetic consumes: their residuals must be zero (checked once at
    /// the end; they are exact from here on)
    checks: Vec<usize>,
    /// an arithmetic's result: tracked into this residual register (None: exact)
    res: Option<usize>,
    /// a store or the last compare of tracked values: residuals to certify
    cert: Vec<usize>,
    /// an arithmetic's destination slot
    slot: Option<usize>,
}

/// A run's 64-bit variant, planned at translation time (the same stack walk as [`Sim`]).
struct P64 {
    vals: [Val; 8],
    off: i32,
    refs: [u8; 3],
    /// the residual is a product's: zero whenever its operands' significands fit 53 bits
    /// together (floats loaded earlier), the case an arithmetic consuming it bets on; a sum's
    /// residual is rarely zero, so a run that consumes one gets no 64-bit variant
    product: [bool; 3],
}

impl P64 {
    fn at(&self, i: u32) -> usize {
        (self.off + i as i32).rem_euclid(8) as usize
    }

    fn set(&mut self, s: usize, v: Val) {
        if let Val::Tr(e) = self.vals[s] {
            self.refs[e] -= 1;
        }
        if let Val::Tr(e) = v {
            self.refs[e] += 1;
        }
        self.vals[s] = v;
    }

    /// The residual `e` is checked zero: every copy of its value is exact.
    fn exact(&mut self, e: usize) {
        for v in &mut self.vals {
            if *v == Val::Tr(e) {
                *v = Val::Ex(53);
            }
        }
        self.refs[e] = 0;
    }

    fn mem(src: ArSrc) -> Val {
        match src {
            ArSrc::Mem(4) => Val::Ex(24),
            ArSrc::MemI(2) => Val::Ex(16),
            ArSrc::MemI(_) => Val::Ex(32),
            _ => Val::Ex(53),
        }
    }

    /// One instruction; None where the 64-bit variant cannot take the run (a division or
    /// square root, a sign operation or an m64 store of a tracked value, more than three
    /// tracked values at once).
    fn step(&mut self, k: Kind, last_com: bool) -> Option<P64Step> {
        let mut st = P64Step::default();
        match k {
            Kind::LdF(b) | Kind::LdI(b) => {
                let w = match (k, b) {
                    (Kind::LdF(_), 4) => 24,
                    (Kind::LdI(_), 2) => 16,
                    (Kind::LdI(_), _) => 32,
                    _ => 53,
                };
                self.off -= 1;
                self.set(self.at(0), Val::Ex(w));
            }
            Kind::Const(_) => {
                self.off -= 1;
                self.set(self.at(0), Val::Ex(1));
            }
            Kind::LdSt(i) => {
                let v = self.vals[self.at(i)];
                self.off -= 1;
                self.set(self.at(0), v);
            }
            Kind::StSt(i, pop) => {
                if i & 7 != 0 {
                    self.set(self.at(i), self.vals[self.at(0)]);
                }
                if pop {
                    self.off += 1;
                }
            }
            Kind::Fxch(i) => {
                let (a, b) = (self.at(0), self.at(i));
                self.vals.swap(a, b);
            }
            Kind::Sign(_) => {
                if matches!(self.vals[self.at(0)], Val::Tr(_)) {
                    return None;
                }
            }
            Kind::Arith {
                kind: op,
                dst,
                src,
                pop,
            } => {
                if op > 5 {
                    return None;
                }
                let y = match src {
                    ArSrc::St(i) => self.vals[self.at(i)],
                    m => Self::mem(m),
                };
                let x = self.vals[self.at(dst)];
                for v in [x, y] {
                    if let Val::Tr(e) = v {
                        if !self.product[e] {
                            return None;
                        }
                        if !st.checks.contains(&e) {
                            st.checks.push(e);
                        }
                    }
                }
                for &e in &st.checks {
                    self.exact(e);
                }
                let w = |v: Val| match v {
                    Val::Ex(w) => w,
                    Val::Tr(_) => 53,
                };
                let res = if op == 1 && w(x) + w(y) <= 53 {
                    Val::Ex(w(x) + w(y))
                } else {
                    let s = self.at(dst);
                    // (the destination's own residual is free once it is overwritten)
                    let e = (0..P64_E.len()).find(|&e| {
                        self.refs[e] == 0 || (self.refs[e] == 1 && self.vals[s] == Val::Tr(e))
                    })?;
                    st.res = Some(e);
                    self.product[e] = op == 1;
                    Val::Tr(e)
                };
                st.slot = Some(self.at(dst));
                self.set(self.at(dst), res);
                if pop {
                    self.off += 1;
                }
            }
            Kind::Com { src, pops, .. } => {
                if last_com {
                    let y = match src {
                        ArSrc::St(i) => self.vals[self.at(i)],
                        m => Self::mem(m),
                    };
                    for v in [self.vals[self.at(0)], y] {
                        if let Val::Tr(e) = v
                            && !st.cert.contains(&e)
                        {
                            st.cert.push(e);
                        }
                    }
                }
                self.off += pops as i32;
            }
            Kind::StF(b, pop) => {
                if let Val::Tr(e) = self.vals[self.at(0)] {
                    // (an m64 store of a tracked value is a run's last instruction, whose C1
                    // would need the 64-bit rounding's direction: per-op)
                    if b == 8 {
                        return None;
                    }
                    st.cert.push(e);
                }
                if pop {
                    self.off += 1;
                }
            }
            _ => return None,
        }
        Some(st)
    }
}

/// A 64-bit variant: its steps and the tracked (slot, residual) pairs.
type P64Plan = (Vec<P64Step>, Vec<(usize, usize)>);

/// The 64-bit variant of a run: its steps and the slots (relative to the entry TOP) whose last
/// value is tracked, the last instruction's own result last (its C1); None: no variant.
fn p64_plan(run: &[(Kind, Option<Mem>, bool)]) -> Option<P64Plan> {
    let mut p = P64 {
        vals: [Val::Ex(53); 8],
        off: 0,
        refs: [0; 3],
        product: [false; 3],
    };
    let last = run.len() - 1;
    let last_com = run.iter().rposition(|r| matches!(r.0, Kind::Com { .. }));
    let mut steps = Vec::with_capacity(run.len());
    for (n, r) in run.iter().enumerate() {
        steps.push(p.step(r.0, Some(n) == last_com)?);
    }
    let mut sim = Sim::new();
    for r in run {
        sim.step(r.0);
    }
    let mut keep: Vec<(usize, usize)> = (0..8)
        .filter(|&s| sim.dirty >> s & 1 != 0)
        .filter_map(|s| match p.vals[s] {
            Val::Tr(e) => Some((s, e)),
            Val::Ex(_) => None,
        })
        .collect();
    // (the last instruction's arithmetic result: its rounding gives the run's C1)
    if let Some(d) = steps[last].slot
        && let Some(i) = keep.iter().position(|&(s, _)| s == d)
    {
        let k = keep.remove(i);
        keep.push(k);
    }
    Some((steps, keep))
}

const CS: R = X16;
const TOP: R = T0;
const TAGS: R = T1;
const P: R = T2;
/// FPSR as read at the entry and at the end (x30: no value lives in it across instructions).
const FPSR: R = 30;
const FA: V = 18;
const FB: V = 19;
const FR: V = 20;
const FE: V = 21;
const FT: V = 22;
const FU: V = 23;
/// `Config::x87_static_arith`: the last inexact m32 store's C1 as an all-ones mask (FACGT), read
/// only by the stubs of its state (v17: no run uses VB; the 64-bit variant is a separate pass).
const C1_MASK: V = 17;
const SW_C1: u64 = 1 << (16 + 9);
/// FPSR at the run's entry, for the rollback (the screen runs' snapshot ends at +88).
const SAVE_FPSR: u32 = super::super::FRAME_X87 + 96;
const ST_OFF: u32 = off::X87 + x87off::ST;
/// Instructions per run at most: a block's 64 (`Config::max_block_insts`). Not more: the guard's
/// TBZs reach the per-op code over every variant's pass (±32 KB, the debug check at 24 KB), and
/// a region path's longer straight runs would not fit their worst forms
/// (`x87_static_long_run_reach`).
const MAX_RUN: usize = 64;

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Unknown,
    Valid,
    Empty,
}

/// A run's stack, simulated at translation time. Slots are stack positions relative to the
/// run's entry TOP (ST(i) of the entry stack is slot i, a push goes to slot 7 = -1).
#[derive(Clone)]
struct Sim {
    slots: [Slot; 8],
    off: i32,
    /// slots that must be valid / empty at the entry (and the valid ones are loaded)
    need_valid: u8,
    need_empty: u8,
    /// slots written (their last value goes back), and slots whose tag may change
    dirty: u8,
    touched: u8,
}

impl Sim {
    fn new() -> Self {
        Sim {
            slots: [Slot::Unknown; 8],
            off: 0,
            need_valid: 0,
            need_empty: 0,
            dirty: 0,
            touched: 0,
        }
    }

    fn at(&self, i: i32) -> usize {
        (self.off + i).rem_euclid(8) as usize
    }

    fn read(&mut self, i: u32) -> bool {
        let s = self.at(i as i32);
        match self.slots[s] {
            Slot::Valid => true,
            Slot::Empty => false,
            Slot::Unknown => {
                self.need_valid |= 1 << s;
                self.slots[s] = Slot::Valid;
                true
            }
        }
    }

    fn write(&mut self, i: u32) {
        let s = self.at(i as i32);
        self.slots[s] = Slot::Valid;
        self.dirty |= 1 << s;
        self.touched |= 1 << s;
    }

    fn push(&mut self) -> bool {
        let s = self.at(-1);
        match self.slots[s] {
            Slot::Valid => return false,
            Slot::Unknown => self.need_empty |= 1 << s,
            Slot::Empty => {}
        }
        self.off -= 1;
        self.write(0);
        true
    }

    fn pop(&mut self) {
        let s = self.at(0);
        self.slots[s] = Slot::Empty;
        self.touched |= 1 << s;
        self.off += 1;
    }

    /// One instruction's stack effects as its fast path and the interpreter have them; false
    /// when it would under- or overflow the stack (its run ends before it).
    fn step(&mut self, k: Kind) -> bool {
        match k {
            Kind::LdF(_) | Kind::LdI(_) | Kind::Const(_) => self.push(),
            Kind::LdSt(n) => self.read(n) && self.push(),
            Kind::StSt(n, pop) => {
                if !self.read(0) {
                    return false;
                }
                self.write(n);
                if pop {
                    self.pop();
                }
                true
            }
            Kind::Fxch(n) => {
                if !(self.read(0) && self.read(n)) {
                    return false;
                }
                self.write(0);
                self.write(n);
                true
            }
            Kind::Sign(_) | Kind::Sqrt => {
                if !self.read(0) {
                    return false;
                }
                self.write(0);
                true
            }
            Kind::Arith { dst, src, pop, .. } => {
                if let ArSrc::St(n) = src
                    && !self.read(n)
                {
                    return false;
                }
                if !self.read(dst) {
                    return false;
                }
                self.write(dst);
                if pop {
                    self.pop();
                }
                true
            }
            Kind::Com { src, pops, .. } => {
                if let ArSrc::St(n) = src
                    && !self.read(n)
                {
                    return false;
                }
                if pops == 2 && !self.read(1) {
                    return false;
                }
                if !self.read(0) {
                    return false;
                }
                for _ in 0..pops {
                    self.pop();
                }
                true
            }
            Kind::ComI { n, pop, .. } => {
                if !(self.read(n) && self.read(0)) {
                    return false;
                }
                if pop {
                    self.pop();
                }
                true
            }
            Kind::StF(_, pop) => {
                if !self.read(0) {
                    return false;
                }
                if pop {
                    self.pop();
                }
                true
            }
            _ => false,
        }
    }
}

/// `Config::x87_range`: a value of a run as floor(log2 |v|) within `lo..=hi`, or zero (zero
/// is always allowed; `lo > hi`: zero only).
#[derive(Clone, Copy)]
struct Rg {
    lo: i32,
    hi: i32,
}

const RG_ZERO: Rg = Rg { lo: 1, hi: 0 };

impl Rg {
    fn zero(self) -> bool {
        self.lo > self.hi
    }
}

/// Smallest window a run is certified for (below it the run keeps FPSR's checks).
const RANGE_MIN: i32 = 16;

/// `Config::x87_range`: whether every value of a run's `pc24` (else 53-bit) variant is zero or
/// a normal double (a normal float at 24 bits) with no rounding past the largest finite one,
/// when the registers it reads first and its m32/m64 float operands are zero or lie in
/// 2^-l..2^(l+1). Divisions and square roots are tested in line for a zero divisor and a
/// negative operand. With `stores`, an FST/FSTP m32 of the 53-bit variant must also fit a
/// normal float (else it is tested in line). `margin`: every value and window also at least
/// 2^(emin + margin) ([`ZONE_MARGIN`]).
fn range_at(
    run: &[(Kind, Option<Mem>, bool)],
    pc24: bool,
    l: i32,
    stores: bool,
    margin: i32,
) -> bool {
    let (emin, emax, grid) = if pc24 {
        (-126, 127, 23)
    } else {
        (-1022, 1023, 52)
    };
    let ld = Rg { lo: -l, hi: l };
    let int = |b: u8| Rg {
        lo: 0,
        hi: if b == 2 { 15 } else { 31 },
    };
    let ok = |r: Rg| r.zero() || (r.lo >= emin + margin && r.hi <= emax);
    if !ok(ld) {
        return false;
    }
    let mut vals: [Option<Rg>; 8] = [None; 8];
    let mut off: i32 = 0;
    let at = |off: i32, i: u32| (off + i as i32).rem_euclid(8) as usize;
    let get = |vals: &mut [Option<Rg>; 8], s: usize| *vals[s].get_or_insert(ld);
    for &(kind, _, _) in run {
        match kind {
            Kind::LdF(_) => {
                off -= 1;
                vals[at(off, 0)] = Some(ld);
            }
            Kind::LdI(b) => {
                off -= 1;
                vals[at(off, 0)] = Some(int(b));
            }
            Kind::Const(one) => {
                off -= 1;
                vals[at(off, 0)] = Some(if one { Rg { lo: 0, hi: 0 } } else { RG_ZERO });
            }
            Kind::LdSt(i) => {
                let v = get(&mut vals, at(off, i));
                off -= 1;
                vals[at(off, 0)] = Some(v);
            }
            Kind::StSt(i, pop) => {
                let v = get(&mut vals, at(off, 0));
                if i & 7 != 0 {
                    vals[at(off, i)] = Some(v);
                }
                if pop {
                    off += 1;
                }
            }
            Kind::Fxch(i) => {
                let (a, b) = (get(&mut vals, at(off, 0)), get(&mut vals, at(off, i)));
                vals[at(off, 0)] = Some(b);
                vals[at(off, i)] = Some(a);
            }
            Kind::Sign(_) => {
                get(&mut vals, at(off, 0));
            }
            Kind::Sqrt => {
                let x = get(&mut vals, at(off, 0));
                let r = if x.zero() {
                    RG_ZERO
                } else {
                    Rg {
                        lo: x.lo.div_euclid(2),
                        hi: (x.hi + 2).div_euclid(2),
                    }
                };
                if !ok(r) {
                    return false;
                }
                vals[at(off, 0)] = Some(r);
            }
            Kind::Arith {
                kind: op,
                dst,
                src,
                pop,
            } => {
                let y = match src {
                    ArSrc::St(i) => get(&mut vals, at(off, i)),
                    ArSrc::Mem(_) => ld,
                    ArSrc::MemI(b) => int(b),
                };
                let x = get(&mut vals, at(off, dst));
                let (a, b) = if matches!(op, 5 | 7) { (y, x) } else { (x, y) };
                // (a product below 2^(lo_a + lo_b) or a quotient below 2^(lo_a - hi_b - 1)
                // never rounds below it; a non-zero sum of two values on the grid of their
                // units in the last place is at least the smaller unit; +2 and +1 cover the
                // rounding up to the next power of two)
                let r = match op {
                    1 if a.zero() || b.zero() => RG_ZERO,
                    1 => Rg {
                        lo: a.lo + b.lo,
                        hi: a.hi + b.hi + 2,
                    },
                    0 | 4 | 5 if a.zero() => b,
                    0 | 4 | 5 if b.zero() => a,
                    0 | 4 | 5 => Rg {
                        lo: a.lo.min(b.lo) - grid,
                        hi: a.hi.max(b.hi) + 2,
                    },
                    _ if a.zero() || b.zero() => RG_ZERO,
                    _ => Rg {
                        lo: a.lo - b.hi - 1,
                        hi: a.hi - b.lo + 1,
                    },
                };
                if !ok(r) {
                    return false;
                }
                vals[at(off, dst)] = Some(r);
                if pop {
                    off += 1;
                }
            }
            Kind::Com { src, pops, .. } => {
                if let ArSrc::St(i) = src {
                    get(&mut vals, at(off, i));
                }
                if pops == 2 {
                    get(&mut vals, at(off, 1));
                }
                get(&mut vals, at(off, 0));
                off += pops as i32;
            }
            Kind::ComI { n, pop, .. } => {
                get(&mut vals, at(off, n));
                get(&mut vals, at(off, 0));
                off += pop as i32;
            }
            Kind::StF(b, pop) => {
                let v = get(&mut vals, at(off, 0));
                // (a double of exponent 127 can round to 2^128 in the FCVT to single: 126)
                if stores && b == 4 && !pc24 && !(v.zero() || (v.lo >= -126 && v.hi <= 126)) {
                    return false;
                }
                if pop {
                    off += 1;
                }
            }
            _ => return false,
        }
    }
    true
}

/// `Config::x87_range`: a run variant's window L (the largest certified, at least
/// [`RANGE_MIN`]) and whether its m32 stores need the in-line range test; None: not certified.
/// (`margin`: [`range_at`]'s.)
fn range_cert(run: &[(Kind, Option<Mem>, bool)], pc24: bool, margin: i32) -> Option<(i32, bool)> {
    let best = |stores: bool| {
        if !range_at(run, pc24, RANGE_MIN, stores, margin) {
            return None;
        }
        let (mut lo, mut hi) = (RANGE_MIN, if pc24 { 126 } else { 1022 } - margin);
        while lo < hi {
            let m = (lo + hi + 1) / 2;
            if range_at(run, pc24, m, stores, margin) {
                lo = m;
            } else {
                hi = m - 1;
            }
        }
        Some(lo)
    };
    let a = best(false)?;
    match best(true) {
        Some(s) if s == a || s >= 64 => Some((s, false)),
        _ => Some((a, true)),
    }
}

/// `Config::x87_neon_zone`: the binades a zone-free run's 53-bit certificate keeps above the
/// double's smallest normal. C1's error-free transforms reach 2^(e - 105) for an operand or result
/// exponent e (an FMA residual of a product, quotient or square root): with every value and window
/// at least 2^(-1022 + 106) none is a denormal FPCR.FZ would flush (24-bit values are normal
/// singles, whose residuals are normal doubles: no margin).
const ZONE_MARGIN: i32 = 106;

/// A planned x87 instruction's kind, memory operand and RIP-relative flag.
type RunKind = (Kind, Option<Mem>, bool);

/// The x87 instructions of the planned run `first..end` (their indexes in the block, the rest
/// being G1's integer instructions) and their kinds, memory operands and RIP-relative flags.
fn run_kinds(insts: &[(u64, Inst, bool)], first: usize, end: usize) -> (Vec<usize>, Vec<RunKind>) {
    let idx: Vec<usize> = (first..end)
        .filter(|&q| matches!(insts[q].1.op, Op::X87(_)))
        .collect();
    let run = idx
        .iter()
        .map(|&q| &insts[q])
        .map(|(_, i, _)| {
            let Op::X87(code) = i.op else { unreachable!() };
            let m = match i.ops[0] {
                Operand::Mem(m) => Some(m),
                _ => None,
            };
            (classify(code).expect("planned form"), m, i.riprel)
        })
        .collect();
    (idx, run)
}

/// `Config::x87_neon_zone`: the planned run `first..end` runs its passes
/// outside the x87 zone: every variant its guard can enter is certified (the 53-bit one with
/// [`ZONE_MARGIN`]), so FPCR.FZ changes none of their values or flags, and no 64-bit pass exists.
/// Never under `Config::afp`: it puts AH, FIZ and NEP into the guest's FPCR, and with
/// AH = 1 the guard's FMAX returns its second operand when either is a NaN, so a NaN passes.
fn zone_free(insts: &[(u64, Inst, bool)], first: usize, end: usize, cfg: &super::Config) -> bool {
    if !(cfg.x87_neon_zone && cfg.x87_range) || cfg.afp {
        return false;
    }
    let (idx, run) = run_kinds(insts, first, end);
    let mid_stores = run[..run.len() - 1]
        .iter()
        .any(|r| matches!(r.0, Kind::StF(..)));
    let p64 = cfg.x87_pc64
        && !cfg.x87_reduced
        && !mid_stores
        && idx.len() == end - first
        && p64_plan(&run).is_some();
    !p64 && range_cert(&run, false, ZONE_MARGIN).is_some() && range_cert(&run, true, 0).is_some()
}

/// The forms a run may hold: (kind, arithmetic?, last of its run?); None for every other.
/// (`stat`, `Config::x87_static`: a store ends no run; `fcomi`, `Config::x87_neon_fcomi`:
/// FCOMI/FUCOMI(P), followed in their run only by [`after_comi`]'s forms.)
fn form(code: u16, i: &Inst, stat: bool, fcomi: bool) -> Option<(Kind, bool, bool)> {
    let mem = matches!(i.ops[0], Operand::Mem(_));
    let k = classify(code)?;
    Some(match k {
        Kind::LdF(4 | 8) | Kind::LdI(2 | 4) if mem => (k, false, false),
        Kind::Const(_) | Kind::LdSt(_) | Kind::StSt(..) | Kind::Fxch(_) | Kind::Sign(_) => {
            (k, false, false)
        }
        Kind::Arith { src, .. } => {
            if matches!(src, ArSrc::Mem(_) | ArSrc::MemI(_)) && !mem {
                return None;
            }
            (k, true, false)
        }
        Kind::Com { src, .. } => {
            if matches!(src, ArSrc::Mem(_) | ArSrc::MemI(_)) && !mem {
                return None;
            }
            (k, false, false)
        }
        Kind::Sqrt => (k, true, false),
        Kind::ComI { .. } if fcomi => (k, false, false),
        Kind::StF(4 | 8, _) if mem => (k, false, !stat),
        _ => return None,
    })
}

/// `Config::x87_static`: the forms a run may hold after its first store. None computes a value,
/// so wherever a failure after a commit is detected every value is exact and C1 is known.
fn after_store(k: Kind) -> bool {
    matches!(
        k,
        Kind::LdF(_)
            | Kind::LdI(_)
            | Kind::Const(_)
            | Kind::LdSt(_)
            | Kind::StSt(..)
            | Kind::Fxch(_)
            | Kind::Sign(_)
            | Kind::StF(..)
    )
}

/// `Config::x87_neon_fcomi`: the forms a run may hold after an FCOMI/FUCOMI(P): register moves
/// and pops, which emit nothing in a pass that could change host NZCV or P (the compare's NZCV
/// saved for the write-back), so the Jcc after `fucomip; fstp %st(0)` reads it there.
fn after_comi(k: Kind) -> bool {
    matches!(k, Kind::StSt(..) | Kind::Fxch(_))
}

/// `Config::x87_static`: whether no operation of a run can raise a floating-point flag or round
/// (loads, constants, register moves, sign operations, and stores of values exact in their
/// format): such a run needs no FPSR at its entry, no check and no PE update, and its rollback
/// puts no FPSR back.
fn exact_run(run: &[(Kind, Option<Mem>, bool)]) -> bool {
    let mut fx = [false; 8];
    let mut off: i32 = 0;
    let at = |off: i32, i: u32| (off + i as i32).rem_euclid(8) as usize;
    for &(k, _, _) in run {
        match k {
            Kind::LdF(_) | Kind::LdI(_) | Kind::Const(_) => {
                off -= 1;
                fx[at(off, 0)] = matches!(k, Kind::LdF(4) | Kind::LdI(2) | Kind::Const(_));
            }
            Kind::LdSt(i) => {
                let f = fx[at(off, i)];
                off -= 1;
                fx[at(off, 0)] = f;
            }
            Kind::StSt(i, pop) => {
                if i & 7 != 0 {
                    fx[at(off, i)] = fx[at(off, 0)];
                }
                off += pop as i32;
            }
            Kind::Fxch(i) => fx.swap(at(off, 0), at(off, i)),
            Kind::Sign(_) => {}
            Kind::StF(b, pop) => {
                if b == 4 && !fx[at(off, 0)] {
                    return false;
                }
                off += pop as i32;
            }
            _ => return false,
        }
    }
    true
}

/// `Config::x87_static`: of the slots a run touched, those whose tag may differ from the entry's
/// (`valid`: the valid ones now): the guard proved the others' entry tags.
fn tag_changes(sim: &Sim, valid: u8) -> u8 {
    sim.touched & !((sim.need_valid & valid) | (sim.need_empty & !valid))
}

/// The runs of `insts` as (first, end) instruction indexes (`stat`: `Config::x87_static`'s).
/// `Config::x87_static_arith`: before `kind` (the stack `cur`, the slots the run reads at its
/// entry `need_valid`, the slots' registers `perm`, the registers the last store's state still
/// needs `snap`, a bit per v24..v31): the slot it writes, a free slot whose register it takes
/// instead and whether the value moves along first (it reads the slot) when the slot's register
/// is in `snap`; Err(the slot) when no slot is free (the pass spills the state's value of the
/// slot to the ST array). A free slot holds nothing anything reads: empty now and not written so
/// far, or untouched by the whole run.
fn rename(
    kind: Kind,
    cur: &Sim,
    need_valid: u8,
    perm: &[V; 8],
    snap: u8,
) -> Result<Option<(usize, usize, bool)>, usize> {
    let (s, rmw) = match kind {
        Kind::LdF(_) | Kind::LdI(_) | Kind::Const(_) | Kind::LdSt(_) => (cur.at(-1), false),
        Kind::StSt(i, _) if i != 0 => (cur.at(i as i32), false),
        Kind::Sign(_) | Kind::Sqrt => (cur.at(0), true),
        Kind::Arith { dst, .. } => (cur.at(dst as i32), true),
        _ => return Ok(None),
    };
    let held = |f: usize| snap >> (perm[f] - 24) & 1 != 0;
    if !held(s) {
        return Ok(None);
    }
    (0..8)
        .find(|&f| {
            f != s
                && !held(f)
                && cur.dirty >> f & 1 == 0
                && match cur.slots[f] {
                    Slot::Empty => true,
                    Slot::Unknown => need_valid >> f & 1 == 0,
                    Slot::Valid => false,
                }
        })
        .map(|f| Some((s, f, rmw)))
        .ok_or(s)
}

/// `Config::x87_g1`: the integer instructions a run may hold between its x87
/// instructions. Each is a commit inside the pass (`Tr::x87_f64_pass`): it touches general
/// registers, flags and at most one memory operand it either reads or writes (never both; PUSH
/// of memory reads it and writes the stack, in the main loop's own order), reads no flag but an
/// INC/DEC's CF (the planner leaves those whose CF is live out), calls nothing and does not branch. PUSH and POP are here for argument
/// pushes between FSTPs.
pub(super) fn g1_int(i: &Inst) -> bool {
    if i.lock || i.rep != Rep::None || i.vex != 0 || i.seg != Seg::None || i.addr_ovr {
        return false;
    }
    let plain = i.ops.iter().all(|o| match o {
        Operand::Gpr { .. } | Operand::Imm(_) | Operand::None => true,
        Operand::Mem(m) => m.seg == Seg::None,
        _ => false,
    });
    if !plain {
        return false;
    }
    let gpr0 = matches!(i.ops[0], Operand::Gpr { .. });
    match i.op {
        Op::Mov | Op::Movzx | Op::Movsx | Op::Lea | Op::Cmp | Op::Test => true,
        Op::Add | Op::Or | Op::And | Op::Sub | Op::Xor => gpr0,
        Op::Inc | Op::Dec | Op::Neg | Op::Not | Op::Pop => gpr0,
        Op::Imul => gpr0 && !matches!(i.ops[1], Operand::None),
        Op::Shl | Op::Shr | Op::Sar => gpr0 && matches!(i.ops[1], Operand::Imm(_)),
        Op::Push => !matches!(i.ops[0], Operand::None),
        _ => false,
    }
}

/// `Config::x87_neon`: FNSTSW AX or FNSTSW m16 with a plain operand, which a run holds as a
/// commit (its pass stores the status word with the run's TOP first).
fn neon_sw(i: &Inst) -> bool {
    i.op == Op::Fnstsw
        && !i.lock
        && i.rep == Rep::None
        && i.vex == 0
        && i.seg == Seg::None
        && !i.addr_ovr
        && match i.ops[0] {
            Operand::Gpr { .. } => true,
            Operand::Mem(m) => m.seg == Seg::None,
            _ => false,
        }
}

/// The most integer instructions one run holds (`Config::x87_g1`; with
/// `Config::x87_neon` its Jccs and FNSTSWs too).
const MAX_RUN_INTS: usize = 32;

/// `short` (`Config::x87_short`): a run also pays from three instructions of any forms
/// (FLD/FSTP ST(i), FXCH, FCOM and loads: pops in a row), and from two when FNSTSW reads the
/// status word right after it (FLD + FCOM + FNSTSW AX + TEST AH + Jcc).
/// `g1` (`Config::x87_g1`, with `arith_ok`: the flags live after each instruction): a run also
/// holds integer instructions ([`g1_int`]; no INC or DEC whose CF is live, which saves it through a
/// call) between its x87 instructions; it starts and ends with an x87 instruction, never holds the
/// block's last two instructions (`exit_rec`), and the length limits count each kind
/// on its own.
/// `neon` (`Config::x87_neon`, with `g1`): such a gap also holds FNSTSW AX/m16 and the Jccs
/// the slice marks (side exits of a block that goes on after them, translate.rs `neon_jcc`).
/// `fcomi` (`Config::x87_neon_fcomi`): FCOMI/FUCOMI(P) too, with only [`after_comi`]'s forms
/// after them in their run (no gap: the run ends at the last of those).
pub(super) fn plan(
    insts: &[(u64, Inst, bool)],
    stat: bool,
    arith_ok: bool,
    short: bool,
    g1: Option<&[u64]>,
    neon: Option<&[bool]>,
    fcomi: bool,
) -> Vec<(usize, usize)> {
    let g1 = g1.filter(|_| stat && arith_ok);
    let mut runs = Vec::new();
    let mut k = 0;
    while k < insts.len() {
        let mut sim = Sim::new();
        let mut j = k;
        // (x87 and integer instructions taken; `end`: after the last x87 instruction)
        let (mut nx, mut ni, mut end) = (0usize, 0usize, k);
        // (Config::x87_static: the end of the run's last store; an operation after the first
        // store cuts the run there, its moves since going to the next run, unless
        // Config::x87_static_arith)
        let mut stored = None;
        // (an FCOMI/FUCOMI(P) taken: moves and pops only from here)
        let mut comi = false;
        while nx < MAX_RUN
            && let Some((_, i, false)) = insts.get(j)
        {
            let Op::X87(code) = i.op else {
                if let Some(live) = g1
                    && !comi
                    && nx > 0
                    && ni < MAX_RUN_INTS
                    && j + 2 < insts.len()
                    && (g1_int(i) || neon.is_some_and(|jx| jx[j] || neon_sw(i)))
                    && !(matches!(i.op, Op::Inc | Op::Dec) && live[j] & crate::state::fl::CF != 0)
                {
                    ni += 1;
                    j += 1;
                    continue;
                }
                break;
            };
            let Some((kind, _, last)) = form(code, i, stat, fcomi) else {
                break;
            };
            if comi && !after_comi(kind) {
                break;
            }
            if let Some(e) = stored
                && !arith_ok
                && !after_store(kind)
            {
                end = e;
                break;
            }
            let mut s = sim.clone();
            if !s.step(kind) {
                break;
            }
            sim = s;
            j += 1;
            nx += 1;
            end = j;
            if stat && matches!(kind, Kind::StF(..)) {
                stored = Some(j);
            }
            comi |= matches!(kind, Kind::ComI { .. });
            if last {
                break;
            }
        }
        // (the run's arithmetic and whether it stores, from `k` to `b`; FNSTSW AX / m16 right
        // after it: the status word read)
        let pays = |b: usize| {
            let (mut nx, mut arith, mut stores) = (0, 0, false);
            for (_, i, _) in &insts[k..b] {
                if let Op::X87(code) = i.op
                    && let Some((kind, a, _)) = form(code, i, stat, fcomi)
                {
                    nx += 1;
                    arith += a as usize;
                    stores |= stat && matches!(kind, Kind::StF(..));
                }
            }
            let sw_next = insts
                .get(b)
                .is_some_and(|(_, i, th)| !th && i.op == Op::Fnstsw);
            arith >= 2
                || (stores && nx >= 3)
                || (short && (nx >= 3 || (nx == 2 && b - k == 2 && sw_next)))
        };
        // (integer instructions after the last x87 one stay out of the run)
        let mut j = end;
        // (`neon`: an FNSTSW gap extends a run only that would pay without it, else the run
        // ends before it as without NEON: a short run whose gaps only it fills grows the block)
        if neon.is_some()
            && let Some(q) = (k..j).find(|&q| insts[q].1.op == Op::Fnstsw)
        {
            let e = (k..q)
                .rev()
                .find(|&p| matches!(insts[p].1.op, Op::X87(_)))
                .map_or(k, |p| p + 1);
            if !pays(e) {
                j = e;
            }
        }
        if pays(j) {
            runs.push((k, j));
        }
        k = j.max(k + 1);
    }
    runs
}

/// `Config::x87_screen_run` beside this: the screened runs cut at the double runs' bounds (a
/// screen run's first pass must not straddle a double run's join), each piece kept when it
/// still holds two arithmetic operations.
pub(super) fn clip(
    screen: Vec<(usize, usize)>,
    f64runs: &[(usize, usize)],
    insts: &[(u64, Inst, bool)],
) -> Vec<(usize, usize)> {
    let cuts: Vec<usize> = f64runs.iter().flat_map(|&(a, b)| [a, b]).collect();
    let arith = |a: usize, b: usize| {
        insts[a..b]
            .iter()
            .filter(|(_, i, _)| matches!(i.op, Op::X87(c) if super::x87::screenable(c, i) == Some(true)))
            .count()
    };
    let mut out = Vec::new();
    for (a, b) in screen {
        let mut at: Vec<usize> = cuts.iter().copied().filter(|&c| a < c && c < b).collect();
        at.sort_unstable();
        at.dedup();
        let mut lo = a;
        for hi in at.into_iter().chain([b]) {
            if arith(lo, hi) >= 2 {
                out.push((lo, hi));
            }
            lo = hi;
        }
    }
    out
}

/// A memory operand's out-of-line edge (an exponent field of zero or all ones): a zero (the
/// bits in `bits` shifted out of the sign are zero) continues at `back`, anything else rolls
/// back.
struct Cold {
    at: usize,
    bits: R,
    sf: bool,
    back: usize,
    /// `Config::x87_static`: the forward deoptimization it takes (None: the rollback)
    to: Option<usize>,
}

/// `Config::x87_static`: a point after a run's first store where a failure deoptimizes forward:
/// instruction `k` of the block (a load or store), the pass's state before it, and its stub.
#[derive(Clone, Copy)]
struct Fwd {
    k: usize,
    /// the slots' registers, the stack offset from the entry TOP, the slots written, those
    /// whose tag may have changed and those valid (Sim)
    perm: [V; 8],
    off: i32,
    dirty: u8,
    touched: u8,
    valid: u8,
    /// `Config::x87_static_arith`: the slots whose value the ST array holds already (spilled)
    mem: u8,
    /// C1 is 0 here (else the status word's register has it, or `C1_MASK` when `c1_mask`)
    c1_zero: bool,
    c1_mask: bool,
    /// the variant is `Config::x87_range`-certified (it read no FPSR flags, PE not folded yet)
    cert: bool,
    /// `Config::x87_g1`: the stub loads CS, TOP and TAGS from the state first (integer code in
    /// its range may have used their registers; the status word there is the commit's)
    reload: bool,
    /// `Config::x87_neon`: the stack offset whose TOP the status word's TOP field holds (0: the
    /// entry TOP; an FNSTSW's gap inserts its own)
    cs_off: i32,
    /// the instruction's code in the pass (its run-table row)
    code: (usize, usize),
    stub: usize,
}

/// `Config::x87_static`: the translation state at a run's first instruction that the per-op code
/// of a forward deoptimization's instruction must start in (`Tr::x87_f64_label`).
type EntryState = (
    bool,
    bool,
    u16,
    u16,
    super::avx::YCache,
    Option<super::flags2::Pend>,
);

/// A run whose first pass is translated.
pub(super) struct Done {
    region: (usize, usize),
    /// the per-op code (the rollback's target)
    slow: usize,
    /// branches (imm19) to the rollback, and the entries' branches for preset MXCSR flags (to
    /// the counted skip)
    rb: Vec<usize>,
    skip: Vec<usize>,
    cold: Vec<Cold>,
    stub: usize,
    /// `Config::x87_range` certified a variant (the rollback may find no FPSR to put back)
    certified: bool,
    /// `Config::x87_static`: an exact run (`exact_run`: no FPSR saved, nothing to put back)
    exact: bool,
    /// `Config::x87_neon_zone`: the passes run outside the x87 zone (its stubs open it for per-op
    /// code in it; X87_NEON_ZONE_RUNS)
    pub(super) ezone: bool,
    /// `Config::x87_static`: the forward deoptimization points of all variants, the branches to
    /// them (position, point), the per-op code of the instructions they enter (index,
    /// position) and the translation state those must start in (the run's first's)
    fwd: Vec<Fwd>,
    fwd_br: Vec<(usize, usize)>,
    /// (index, position, `Config::x87_neon`: the x87 zone open there in the per-op code, else a
    /// stub entering it closes the zone first)
    labels: Vec<(usize, usize, bool)>,
    /// `Config::x87_neon`: the states at the run's Jccs (a side exit's, not a failure's: no
    /// label, no row) and the branches to their stubs before the slots (position, state)
    xfwd: Vec<Fwd>,
    xbr: Vec<(usize, usize)>,
    /// (`X87_NEON_JCC`, `X87_NEON_FNSTSW`: the run's Jccs and FNSTSWs)
    pub(super) neon: (usize, usize),
    s0: (Option<(u64, u8)>, EntryState),
    /// (`X87_STATIC_RUNS`, `X87_STATIC_STORES`: a run only the switch admits, its stores
    /// before its last instruction)
    pub(super) stat: (bool, usize),
    /// (`X87_SHORT_RUNS`: a run only `Config::x87_short` admits)
    pub(super) short: bool,
    /// `Config::x87_g1`: a run with integer instructions: the translation state its first pass
    /// had at each forward state (by the instruction it enters), at its end, and its integer
    /// instructions (`X87_G1_INTS`)
    pub(super) g1: Option<G1Done>,
}

/// [`Done::g1`]: the states by entered instruction, the end state, the integer instructions.
pub(super) type G1Done = (Vec<(usize, G1State)>, G1State, usize);

impl Done {
    /// True when any rollback, cold memory-edge return, forward-deopt label, or side-exit return
    /// of this run rejoins the main body at or after byte offset `byte_off`.
    pub(super) fn joins_at_or_after(&self, byte_off: usize) -> bool {
        self.slow >= byte_off
            || self.cold.iter().any(|c| c.back >= byte_off)
            || self.labels.iter().any(|l| l.1 >= byte_off)
            || self.xbr.iter().any(|&(p, _)| p + 4 >= byte_off)
    }

    /// `Config::x87_neon`: no side exit's branch is left a placeholder (`B .`).
    pub(super) fn exits_patched(&self, code: &[u32]) -> bool {
        self.xbr.iter().all(|&(p, _)| code[p / 4] != 0x1400_0000)
    }

    /// The run's rows of the block's run table (defer.rs `run_table`): its forward
    /// deoptimizations' (`Config::x87_static`), found first, then the run's own (always rolled
    /// back).
    pub(super) fn rows(&self) -> impl Iterator<Item = [u32; 4]> + '_ {
        self.fwd
            .iter()
            .map(|f| (f.code.0, f.code.1, f.stub))
            .chain([(self.region.0, self.region.1, self.stub)])
            .map(|(lo, hi, stub)| [lo as u32, hi as u32, stub as u32, super::x87run::TABLE_KIND])
    }
}

/// `Config::x87_g1`: the main loop's per-instruction facts a pass needs to translate a run's
/// integer instructions as the main loop does.
#[derive(Clone, Copy)]
pub(super) struct G1Ctx<'a> {
    pub(super) insts: &'a [(u64, Inst, bool)],
    pub(super) live: &'a [u64],
    pub(super) elide: &'a [bool],
    pub(super) inl: &'a [Inl],
    /// the instructions' places in their region (the main loop's `Tr::rg`)
    pub(super) rg: &'a [Option<RgInst>],
}

/// `Config::x87_g1`: the translation state an integer instruction's translation reads and
/// changes (defer.rs `TrState` with flags2's record and the fence mark).
#[derive(Clone, Copy, PartialEq)]
pub(super) struct G1State {
    known: Option<(u64, u8)>,
    nzcv: Option<u64>,
    nz_cur: Option<u64>,
    elide: bool,
    mmx_run: bool,
    mmx_se: u16,
    hi_zero: u16,
    yc: super::avx::YCache,
    xeq: [u8; 16],
    gpr_alias: [(u8, u8); 16],
    f2: Option<super::flags2::Pend>,
    fop_stale: bool,
    prev_fence: bool,
    /// `Config::x87_neon`: the x87 zone open (the per-op code closes it before a Jcc)
    x87z: bool,
}

/// `Config::x87_g1`: what a pass changes and the per-op code must start without.
struct G1Save {
    st: G1State,
    f2_nz: Option<usize>,
    mem_hint: Option<(Mem, R, i32)>,
    inl: Inl,
}

/// One variant's bookkeeping while its code is emitted.
struct Pass {
    rb: Vec<usize>,
    cold: Vec<Cold>,
    join: usize,
    /// `Config::x87_range`: the certified window L (memory floats' exponents tested against
    /// it; no FPSR check at the end) and whether m32 stores test their range
    cert: Option<(i32, bool)>,
    /// `Config::x87_static`: the forward deoptimization the current instruction's failures
    /// take (None: the rollback), and the branches (imm19) to such points
    to: Option<usize>,
    fwd_br: Vec<(usize, usize)>,
}

impl Pass {
    fn new(cert: Option<(i32, bool)>) -> Self {
        Pass {
            rb: Vec::new(),
            cold: Vec::new(),
            join: 0,
            cert,
            to: None,
            fwd_br: Vec::new(),
        }
    }

    /// A branch (imm19) taken on a failure of the current instruction.
    fn fail(&mut self, at: usize) {
        match self.to {
            Some(f) => self.fwd_br.push((at, f)),
            None => self.rb.push(at),
        }
    }
}

impl Tr<'_> {
    /// Before instruction `k` (after its zone switch and pending tails' check): a double run
    /// starting here gets its first pass, the guard first; the main loop then translates the
    /// run's instructions as usual, which is the per-op code the guard and the rollback fall
    /// back to.
    pub(super) fn x87_f64_begin(&mut self, k: usize, insts: &[(u64, Inst, bool)], g1: G1Ctx) {
        while self
            .x87_f64_runs
            .get(self.x87_f64_next)
            .is_some_and(|r| r.0 < k)
        {
            self.x87_f64_next += 1;
        }
        let ezone = std::mem::take(&mut self.x87_ez);
        let Some((first, end)) = self.x87_f64_run_at(k) else {
            // (never with a zone-free run, whose run is the one here: the per-op code's zone)
            if ezone {
                self.x87_zone(true);
                self.x87z = true;
            }
            return;
        };
        self.x87_f64_next += 1;
        if !self.x87_tail.is_empty() {
            self.x87_tails(true);
        }
        // (Config::x87_g1: `idx`, each x87 instruction's index in the block; the integer
        // instructions between two of them are their gap)
        let (idx, run) = run_kinds(insts, first, end);
        let has_int = idx.len() != end - first;
        let mut sim = Sim::new();
        for &(kind, _, _) in &run {
            assert!(sim.step(kind), "x87 f64 run: planned stack effects");
        }
        // (Config::x87_neon_zone: what the main loop's zone open did first, Tr::x87_zone)
        if ezone && self.cfg.ywb {
            self.yflush();
        }
        // Clear stale FOP before the entry guard so fast passes (`p53`/`p24`/`p64`) and the
        // per-op `slow` fallback all start with valid `FOP` (`f2_canon` already ran; 0 words clean).
        self.fop_clear_if_dirty();
        let start = self.a.pos();
        self.bounds.push((start as u32, insts[first].0));
        let mut skip19 = Vec::new();
        let mut skip14 = Vec::new();
        let mut skip = Vec::new();
        if ezone {
            self.x87_f64_zone_check(&mut skip);
            // (the translation state as the per-op code has it, which opens the zone: labels,
            // G1's states and the join compare against it)
            self.x87z = true;
        }
        // the control word: IM..PM set, PC 00 or 10 (bit 8 clear), RC 00; with
        // Config::x87_reduced any PC (64 and the reserved 01 computing as 53)
        self.a.ldr_uoff(4, CS, ST, off::X87_CW_SW);
        let reduced = self.cfg.x87_reduced;
        // Config::x87_pc64: PC 64 (and 01) take the run's 64-bit variant when it has one
        let pc64 = self.cfg.x87_pc64 && !reduced;
        // (Config::x87_static: a store before the last instruction leaves no 64-bit variant)
        let mid_stores = run[..run.len() - 1]
            .iter()
            .filter(|r| matches!(r.0, Kind::StF(..)))
            .count();
        let plan64 = if pc64 && mid_stores == 0 && !has_int {
            p64_plan(&run)
        } else {
            None
        };
        let mut fwd = Vec::new();
        let exact = self.cfg.x87_static && plan64.is_none() && exact_run(&run);
        self.a
            .mov_imm(false, X17, if reduced || pc64 { 0xc3f } else { 0xd3f });
        self.a.and(false, X17, CS, X17);
        self.a.cmp_imm(false, X17, 0x3f);
        skip19.push(self.a.bcond_fwd(Cond::Ne));
        // no kept 80-bit value (with Config::x87_pc64: in the registers the run reads, below;
        // the write-back clears those of the registers it writes)
        if !pc64 {
            self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
            skip19.push(self.a.cbz_fwd(false, true, X17));
        }
        // Config::x87_range: each variant's certified window (None: FPSR's checks)
        // (Config::x87_neon_zone: the 53-bit window with ZONE_MARGIN, zone_free's)
        let (c53, c24) = if self.cfg.x87_range {
            (
                range_cert(&run, false, if ezone { ZONE_MARGIN } else { 0 }),
                range_cert(&run, true, 0),
            )
        } else {
            (None, None)
        };
        debug_assert!(
            !ezone || (c53.is_some() && c24.is_some() && plan64.is_none()),
            "a zone-free run with a variant that is not certified"
        );
        let certified = c53.is_some() || c24.is_some();
        if !certified && !exact {
            self.x87_f64_fpsr(&mut skip);
        }
        self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
        self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        // the tags by slot (bit j: ST(j) of the entry stack): valid where the run reads first,
        // empty where it pushes first
        let mask = (sim.need_valid | sim.need_empty) as u64;
        if mask != 0 {
            self.a.orr_lsl(false, X17, TAGS, TAGS, 8);
            self.a.lsrv(false, X17, X17, TOP);
            if !self.a.and_imm(false, X17, X17, mask) {
                self.a.mov_imm(false, AD, mask);
                self.a.and(false, X17, X17, AD);
            }
            self.a.cmp_imm(false, X17, sim.need_valid as u32);
            skip19.push(self.a.bcond_fwd(Cond::Ne));
        }
        if pc64 && sim.need_valid != 0 {
            // (EXACT_MASK: bit p an 80-bit value, bit 8 + p an integer, by physical register)
            self.a.ldr_uoff(4, X17, ST, off::X87 + x87off::EXACT_MASK);
            self.a.lsr_imm(false, AD, X17, 8);
            self.a.orr(false, X17, X17, AD);
            assert!(self.a.and_imm(false, X17, X17, 0xff));
            self.a.orr_lsl(false, X17, X17, X17, 8);
            self.a.lsrv(false, X17, X17, TOP);
            if !self.a.and_imm(false, X17, X17, sim.need_valid as u64) {
                self.a.mov_imm(false, AD, sim.need_valid as u64);
                self.a.and(false, X17, X17, AD);
            }
            skip19.push(self.a.cbz_fwd(false, true, X17));
        }
        // the registers read first, into their slots' copies; NaNs and infinities (|v| >= inf
        // or unordered) take the per-op code (FA: the larger bit pattern, CMHI + BIT, not FMAX,
        // as in Tr::arith)
        let loaded: Vec<usize> = (0..8).filter(|s| sim.need_valid >> s & 1 != 0).collect();
        if !self.cfg.x87_static || !loaded.is_empty() {
            self.a.add_imm(true, AD, ST, ST_OFF);
        }
        for (n, &s) in loaded.iter().enumerate() {
            let v = 24 + s as V;
            if s == 0 {
                self.a.vldr_reg(8, v, AD, TOP, true);
            } else {
                self.a.add_imm(false, X17, TOP, s as u32);
                self.a.and_imm(false, X17, X17, 7);
                self.a.vldr_reg(8, v, AD, X17, true);
            }
            // (Config::x87_range: FU = the smallest non-zero magnitude, a zero's all-ones mask
            // being a NaN FMINNM passes over; NaN when all are zero. The x86-64 compatibility
            // mode changes FMINNM only for a quiet against a signalling NaN (nanprobe "fminnm"
            // rows: its 6 differences are qa/qb/nq against sa/sb; nq, a negative quiet NaN as
            // the mask is, against numbers and itself is the same), and FU counts only when no
            // value is a NaN)
            // (Config::x87_neon_zone: the zero mask in integers, |v|'s bits, under FPCR.FZ too,
            // where FCMEQ takes a denormal for a zero)
            if n == 0 {
                self.a.fabs_d(FA, v);
                if certified && ezone {
                    self.a.cmeq0_d(FU, FA);
                    self.a.orr_8b(FU, FU, FA);
                } else if certified {
                    self.a.fcmeq0_s(true, FU, v);
                    self.a.orr_8b(FU, FU, FA);
                }
            } else {
                self.a.fabs_d(FT, v);
                self.a.cmhi_v(3, FE, FT, FA);
                self.a.bit(FA, FT, FE);
                if certified {
                    if ezone {
                        self.a.cmeq0_d(FE, FT);
                    } else {
                        self.a.fcmeq0_s(true, FE, v);
                    }
                    self.a.orr_8b(FE, FE, FT);
                    self.a.fminnm_d(FU, FU, FE);
                }
            }
        }
        if !loaded.is_empty() {
            self.a.mov_imm(true, X17, f64::INFINITY.to_bits());
            self.a.fmov_to_fp(true, FT, X17);
            self.a.fcmp_s(true, FA, FT);
            skip19.push(self.a.bcond_fwd(Cond::Hs));
        }
        let p64_at = pc64.then(|| self.a.tbz_fwd(true, CS, 8));
        let pc24 = if reduced {
            assert!(self.a.tst_imm(false, CS, 0x300));
            self.a.bcond_fwd(Cond::Eq)
        } else {
            self.a.tbz_fwd(false, CS, 9)
        };
        // 53-bit precision: SW.PE set, or FPSR.IXC clear (then PE |= IXC at the end).
        // Config::x87_range: the window, then FPSR read only with SW.PE clear; with it set the
        // rollback's saved FPSR is all ones (nothing to put back: the pass can raise only IXC,
        // which the per-op code raises again)
        // (Config::x87_static: an exact run neither reads nor changes PE)
        if exact {
            if let Some((l, _)) = c53
                && !loaded.is_empty()
            {
                self.x87_f64_window(l, &mut skip19);
            }
        } else if let Some((l, _)) = c53 {
            if !loaded.is_empty() {
                self.x87_f64_window(l, &mut skip19);
            }
            let pe = self.a.tbz_fwd(true, CS, 16 + 5);
            self.a.mrs_fpsr(FPSR);
            skip14.push(self.a.tbz_fwd(true, FPSR, 4));
            self.a.str_uoff(8, FPSR, a64::SP, SAVE_FPSR);
            let body = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_tbz(pe, here);
            self.a.movn(true, X17, 0, 0);
            self.a.str_uoff(8, X17, a64::SP, SAVE_FPSR);
            let here = self.a.pos();
            self.a.fix_bcond(body, here);
        } else {
            if certified {
                self.x87_f64_fpsr(&mut skip);
            }
            let pe = self.a.tbz_fwd(true, CS, 16 + 5);
            skip14.push(self.a.tbz_fwd(true, FPSR, 4));
            let here = self.a.pos();
            self.a.fix_tbz(pe, here);
        }
        // (Config::x87_g1: each variant's pass translates the run's integer instructions from
        // the translation state they have in the main loop, which the per-op code then starts
        // from again; the pass records it at each forward state, and the per-op code must arrive
        // at those instructions and at the join in the same state, else the block goes again
        // without G1)
        let g1s = has_int.then(|| {
            self.yc.forget();
            self.mem_hint = None;
            self.x87_g1_save()
        });
        let gctx = has_int.then_some(g1);
        let mut g1_labels = Vec::new();
        let mut xfwd = Vec::new();
        let p53 = self.x87_f64_pass(
            false,
            &run,
            &sim,
            (c53, exact, ezone),
            &idx,
            gctx,
            has_int.then_some(&mut g1_labels),
            &mut fwd,
            &mut xfwd,
        );
        let g1_end = g1s.as_ref().map(|s| {
            let end = self.x87_g1_state();
            self.x87_g1_restore(s);
            end
        });
        // 24-bit precision: SW.PE and FPSR.IXC set (the FCVTs' IXC changes nothing); the
        // registers read first 24-bit (their 29 low significand bits zero)
        let here = self.a.pos();
        if reduced {
            self.a.fix_bcond(pc24, here);
        } else {
            self.x87_f64_fix_tbz(pc24, here);
        }
        if !exact {
            skip14.push(self.a.tbz_fwd(false, CS, 16 + 5));
            // (Config::x87_range: IXC must be set, as without it; IOC/DZC/OFC/UFC are not read)
            if c24.is_some() {
                self.a.mrs_fpsr(FPSR);
                self.a.str_uoff(8, FPSR, a64::SP, SAVE_FPSR);
            } else if certified {
                self.x87_f64_fpsr(&mut skip);
            }
            skip14.push(self.a.tbz_fwd(false, FPSR, 4));
        }
        if let Some((l, _)) = c24
            && !loaded.is_empty()
        {
            self.x87_f64_window(l, &mut skip19);
        }
        for (n, &s) in loaded.iter().enumerate() {
            let v = 24 + s as V;
            if n == 0 {
                self.a.fmov_from_fp(true, P, v);
            } else {
                self.a.fmov_from_fp(true, X17, v);
                self.a.orr(true, P, P, X17);
            }
        }
        if !loaded.is_empty() {
            assert!(self.a.tst_imm(true, P, 0x1fff_ffff));
            skip19.push(self.a.bcond_fwd(Cond::Ne));
        }
        let p24 = self.x87_f64_pass(
            true,
            &run,
            &sim,
            (c24, exact, ezone),
            &idx,
            gctx,
            None,
            &mut fwd,
            &mut xfwd,
        );
        if let (Some(s), Some(end)) = (&g1s, g1_end) {
            if self.x87_g1_state() != end {
                self.x87_g1_failed = true;
            }
            self.x87_g1_restore(s);
        }
        // 64-bit precision: SW.PE and FPSR.IXC set (PE and MXCSR.PE change nothing)
        let mut p64 = None;
        if let Some(at) = p64_at {
            if let Some((steps, keep)) = &plan64 {
                let here = self.a.pos();
                self.x87_f64_fix_tbz(at, here);
                if certified {
                    self.x87_f64_fpsr(&mut skip);
                }
                skip14.push(self.a.tbz_fwd(false, CS, 16 + 5));
                skip14.push(self.a.tbz_fwd(false, FPSR, 4));
                p64 = Some(self.x87_f64_pass64(&run, &sim, steps, keep));
                X87_PC64_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                skip14.push(at);
            }
        }
        let slow = self.a.pos();
        for p in skip19 {
            self.a.fix_bcond(p, slow);
        }
        for p in skip14 {
            self.x87_f64_fix_tbz(p, slow);
        }
        if ezone {
            // (Config::x87_neon_zone: the per-op code computes under the default FPCR; its end
            // closes the zone again before the join, Tr::x87_f64_note)
            let t = self.a.tag(cause::FPCR);
            self.x87_zone_body(true);
            self.a.untag(t);
        }
        // (the per-op code is entered from the guard and the rollback: nothing is carried
        // into it, and v24..v31 hold no upper-half copies any more)
        self.yc.forget();
        if self.cfg.lazy_fault_flags {
            self.gpr_alias_clear();
        }
        self.x87_done = usize::MAX;
        self.x87_vc = 0;
        self.x87_off = 0;
        self.x87_top_stale = false;
        let (mut rb, mut cold, mut fwd_br) = (p53.rb, p53.cold, p53.fwd_br);
        rb.extend(p24.rb);
        cold.extend(p24.cold);
        fwd_br.extend(p24.fwd_br);
        let mut joins = vec![p53.join, p24.join];
        if let Some(p) = p64 {
            rb.extend(p.rb);
            cold.extend(p.cold);
            fwd_br.extend(p.fwd_br);
            joins.push(p.join);
        }
        self.x87_f64_join = Some((end, joins));
        let arith = run
            .iter()
            .filter(|r| matches!(r.0, Kind::Arith { .. } | Kind::Sqrt))
            .count();
        self.x87_f64_done.push(Done {
            region: (start, slow),
            slow,
            rb,
            skip,
            cold,
            stub: 0,
            certified,
            exact,
            ezone,
            fwd,
            fwd_br,
            labels: Vec::new(),
            xfwd,
            xbr: std::mem::take(&mut self.x87_xits),
            neon: (
                (first..end).filter(|&q| insts[q].1.op == Op::Jcc).count(),
                (first..end)
                    .filter(|&q| insts[q].1.op == Op::Fnstsw)
                    .count(),
            ),
            s0: (
                self.known,
                (
                    self.elide,
                    self.mmx_run,
                    self.mmx_se,
                    self.hi_zero,
                    self.yc,
                    self.f2,
                ),
            ),
            stat: (mid_stores > 0 || arith < 2, mid_stores),
            short: arith < 2 && !run.iter().any(|r| matches!(r.0, Kind::StF(..))),
            g1: g1_end.map(|g| (g1_labels, g, end - first - idx.len())),
        });
    }

    /// `Config::x87_neon`: a failure flag set since `f0` (G1's, step 1's) is the current run's;
    /// when it holds a Jcc or FNSTSW the block goes again without NEON first.
    pub(super) fn x87_neon_blame(&mut self, f0: (bool, bool)) {
        if (self.x87_g1_failed && !f0.0 || self.x87_static_failed && !f0.1)
            && self.x87_f64_done.last().is_some_and(|d| d.neon != (0, 0))
        {
            self.x87_neon_failed = true;
        }
    }

    /// After instruction `k` of the main loop: the end of a run's per-op code is where its
    /// first pass joins.
    pub(super) fn x87_f64_note(&mut self, k: usize) {
        if self.x87_f64_join.as_ref().is_none_or(|j| j.0 != k + 1) {
            return;
        }
        let (_, joins) = self.x87_f64_join.take().unwrap();
        // (Config::x87_neon_zone: the per-op code leaves the zone it opened, so that it is closed
        // at the join on both paths)
        let x87z = self.x87z;
        if x87z && self.x87_f64_done.last().is_some_and(|d| d.ezone) {
            let t = self.a.tag(cause::FPCR);
            self.x87_zone_body(false);
            self.a.untag(t);
            self.x87z = false;
        }
        let here = self.a.pos();
        for p in joins {
            self.a.patch(p, a64::b_word(p, here));
        }
        // (Config::x87_g1: both paths translated the integer instructions; they must leave the
        // same translation state, and NZCV and the address hint are not carried past the join)
        // (the stubs' path may leave the producer's kind unknown, as at a label)
        if let Some((_, end, _)) = self.x87_f64_done.last().and_then(|d| d.g1.as_ref())
            && (self.known.is_some() && self.known != end.known
                || G1State {
                    known: end.known,
                    gpr_alias: end.gpr_alias,
                    x87z,
                    ..self.x87_g1_state()
                } != *end)
        {
            self.x87_g1_failed = true;
        }
        if self.x87_f64_done.last().is_some_and(|d| d.g1.is_some()) {
            self.f2_nz = None;
            self.mem_hint = None;
        }
        // (the two paths leave different registers: nothing carried past the join)
        if self.cfg.lazy_fault_flags {
            self.gpr_alias_clear();
        }
        self.x87_done = usize::MAX;
        self.x87_vc = 0;
        self.x87_off = 0;
        self.x87_top_stale = false;
    }

    /// Before instruction `k` of the main loop (`Config::x87_static`): an instruction of the
    /// current run that a forward deoptimization enters gets its per-op code's position here,
    /// with nothing carried into it (the stub leaves x87 state in memory) and the translation
    /// state the run's first instruction had (the stubs' path comes from there; else the block
    /// is translated again without double runs).
    pub(super) fn x87_f64_label(&mut self, k: usize, x87: bool) {
        if self.x87_f64_join.is_none()
            || !self
                .x87_f64_done
                .last()
                .is_some_and(|d| d.fwd.iter().any(|f| f.k == k))
        {
            return;
        }
        self.yc.forget();
        if self.cfg.lazy_fault_flags {
            self.gpr_alias_clear();
        }
        self.x87_done = usize::MAX;
        self.x87_vc = 0;
        self.x87_off = 0;
        self.x87_top_stale = false;
        // (what the per-op code assumes here must hold on the stubs' path: no flags in NZCV,
        // which the pass clobbers; a producer known only if the same one; the rest unchanged)
        let s = (
            self.elide,
            self.mmx_run,
            self.mmx_se,
            self.hi_zero,
            self.yc,
            self.f2,
        );
        let (known, flat, here) = (
            self.known,
            self.nzcv.or(self.nz_cur).is_none(),
            self.a.pos(),
        );
        // (Config::x87_g1: as the pass had it at the state that enters here; NZCV may hold a
        // producer only where an x87 instruction, which reads none, comes first; the flags
        // producer's NZCV is not known to hold on the stubs' path)
        if let Some((st, _, _)) = self.x87_f64_done.last().and_then(|d| d.g1.as_ref()) {
            let cur = self.x87_g1_state();
            // (an integer instruction where NZCV caches a producer whose record is in place:
            // the per-op code from here reads the record, not NZCV)
            let cached = !flat && !x87 && cur.known.is_some() && cur.f2.is_none();
            let ok = st.iter().find(|s| s.0 == k).is_some_and(|(_, r)| {
                (flat || x87 || cached)
                    && (cur.known.is_none() || cur.known == r.known)
                    && G1State {
                        known: r.known,
                        nzcv: r.nzcv,
                        nz_cur: r.nz_cur,
                        gpr_alias: r.gpr_alias,
                        ..cur
                    } == *r
            });
            if cached {
                (self.nzcv, self.nz_cur) = (None, None);
            }
            if !ok {
                self.x87_g1_failed = true;
            }
            self.f2_nz = None;
            self.mem_hint = None;
            let d = self.x87_f64_done.last_mut().expect("the current run");
            d.labels.push((k, here, self.x87z));
            return;
        }
        let d = self.x87_f64_done.last_mut().expect("the current run");
        if !flat || (known.is_some() && known != d.s0.0) || s != d.s0.1 {
            self.x87_static_failed = true;
        }
        d.labels.push((k, here, self.x87z));
    }

    /// A memory operand (`n` bytes, float or integer) into `v`. Floats: the exponent field
    /// tested in integers first (today's `load_mem_float`), zero continuing from out of line;
    /// under 24-bit precision an m64 float or an m32 integer must be 24-bit.
    fn x87_f64_load(&mut self, n: u8, int: bool, m: &Mem, v: V, pc24: bool, p: &mut Pass) {
        self.ld(n, P, m);
        if int {
            self.a.sxt(P, P, n);
            if pc24 && n == 4 {
                // (after a commit the slot's register keeps its value until the test passed:
                // a forward deoptimization writes it back)
                let d = if p.to.is_some() { FT } else { v };
                self.a.scvtf(true, true, d, P);
                self.a.fmov_from_fp(true, X17, d);
                assert!(self.a.tst_imm(true, X17, 0x1fff_ffff));
                let at = self.a.bcond_fwd(Cond::Ne);
                p.fail(at);
                if d != v {
                    self.a.fmov_d(v, d);
                }
            } else {
                self.a.scvtf(true, true, v, P);
            }
            return;
        }
        let sf = n == 8;
        if sf {
            self.a.ubfx(true, X17, P, 52, 11);
        } else {
            self.a.ubfx(false, X17, P, 23, 8);
        }
        // (`Config::x87_range`: the exponent field within the certified window)
        let (bias, top) = if sf { (1023, 0x7fe) } else { (127, 0xfe) };
        let (lo, hi) = match p.cert {
            Some((l, _)) => ((bias - l).max(1), (bias + l).min(top)),
            None => (1, top),
        };
        self.a.sub_imm(false, X17, X17, lo as u32);
        self.a.cmp_imm(false, X17, (hi - lo + 1) as u32);
        let at = self.a.bcond_fwd(Cond::Hs);
        p.cold.push(Cold {
            at,
            bits: P,
            sf,
            back: self.a.pos(),
            to: p.to,
        });
        if sf {
            if pc24 {
                assert!(self.a.tst_imm(true, P, 0x1fff_ffff));
                let at = self.a.bcond_fwd(Cond::Ne);
                p.fail(at);
            }
            self.a.fmov_to_fp(true, v, P);
        } else {
            self.a.fmov_to_fp(false, v, P);
            self.a.fcvt_ds(v, v);
        }
    }

    /// The planned run starting at block instruction `k` (past the runs before it) when its first
    /// pass is translated there: not inside another run's per-op code, a deferred run or a
    /// screened run.
    fn x87_f64_run_at(&self, k: usize) -> Option<(usize, usize)> {
        let &(first, end) = self.x87_f64_runs[self.x87_f64_next..]
            .iter()
            .find(|r| r.0 >= k)?;
        (first == k
            && self.x87_f64_join.is_none()
            && self.defer.is_none()
            && self.x87_scr.is_none())
        .then_some((first, end))
    }

    /// The main loop, before x87 instruction `k` outside the x87 zone (`Config::x87_neon_zone`):
    /// whether a zone-free run ([`zone_free`]) starts here, whose first pass then runs under the
    /// guest's FPCR and whose per-op code opens the zone itself ([`Tr::x87_f64_begin`]).
    pub(super) fn x87_f64_zone_free(&mut self, k: usize, insts: &[(u64, Inst, bool)]) -> bool {
        self.x87_ez = self
            .x87_f64_run_at(k)
            .is_some_and(|(first, end)| zone_free(insts, first, end, &self.cfg));
        self.x87_ez
    }

    /// `Config::x87_neon_zone`: a zone-free run's entry, to `skip` (the counted skip, then the
    /// per-op code, which opens the zone) unless the guest's FPCR is one its certified passes
    /// compute under as under the default: RMode nearest (MXCSR.RC), no IDE (FTZ without DAZ:
    /// the guard's FP screen of a denormal register raises IDC), and with the hardware trap
    /// stubs (`Stubs::hw`: IOE, DZE, OFE for unmasked IM, ZM, OM) IM, DM, ZM and OM masked (the
    /// guard's FMAX raises IOC for a signalling NaN), and MXCSR's reserved bits 16-31 clear
    /// (legacy LDMXCSR, FXRSTOR and a context write store them unchecked, and `fpcr_stub`
    /// reads RC from bits 13-14 whatever they hold). AH is never set: `fpcr_stub` sets it only
    /// under `Config::afp` (test `fpcr_stub_never_sets_afp_bits`), where [`zone_free`]
    /// refuses. DAZ alone fails it too (under AFPCR it runs generated code). Under
    /// DAZ|FTZ a pass runs under the guest's AFPCR DAZ and FTZ on a compatibility-mode thread
    /// (FPCR.FZ on a plain one): no value it computes or loads is a denormal or rounds into
    /// their range ([`ZONE_MARGIN`], the operands' out-of-line edges, the window's integer zero
    /// mask), so neither flushes anything. Scratch X16, X17, NZCV (the guard's own).
    fn x87_f64_zone_check(&mut self, skip: &mut Vec<usize>) {
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        self.a.lsr_imm(false, X17, X16, 16);
        skip.push(self.a.cbz_fwd(false, true, X17));
        // (X17 = MXCSR ^ MXCSR >> 9: bit 6 FTZ ^ DAZ, set for FTZ alone and for DAZ alone, which
        // runs no generated code; bits 7-14 the masks and RC)
        self.a.eor_lsr(false, X17, X16, X16, 9);
        if self.stubs.hw != 0 {
            assert!(self.a.orr_imm(false, X17, X17, 0x1800));
            assert!(self.a.eor_imm(false, X17, X17, 0x1f80));
        } else {
            assert!(self.a.and_imm(false, X17, X17, !0x1f80u64 & 0xffff_ffff));
        }
        assert!(self.a.tst_imm(false, X17, 0x7fc0));
        skip.push(self.a.bcond_fwd(Cond::Ne));
    }

    /// FPSR without IOC/DZC/OFC/UFC (MXCSR's IE/ZE/OE/UE), which the end check could not tell
    /// from the pass's own (else to the counted skip, `skip`); kept for the rollback.
    fn x87_f64_fpsr(&mut self, skip: &mut Vec<usize>) {
        self.a.mrs_fpsr(FPSR);
        assert!(self.a.tst_imm(true, FPSR, 0xf));
        skip.push(self.a.bcond_fwd(Cond::Ne));
        self.a.str_uoff(8, FPSR, a64::SP, SAVE_FPSR);
    }

    /// `Config::x87_range`: the registers a run reads first within its window (FA: their
    /// largest magnitude, below 2^(l+1); FU: their smallest non-zero one, NaN when all are
    /// zero, at least 2^-l), else the per-op code. Scratch FT, X17.
    fn x87_f64_window(&mut self, l: i32, skip: &mut Vec<usize>) {
        self.a.mov_imm(true, X17, ((1024 + l) as u64) << 52);
        self.a.fmov_to_fp(true, FT, X17);
        self.a.fcmp_s(true, FA, FT);
        skip.push(self.a.bcond_fwd(Cond::Hs));
        self.a.mov_imm(true, X17, ((1023 - l) as u64) << 52);
        self.a.fmov_to_fp(true, FT, X17);
        self.a.fcmp_s(true, FU, FT);
        skip.push(self.a.bcond_fwd(Cond::Mi));
    }

    /// The guard's TBZ at `at` to `to` (a variant's pass or the per-op code); past its reach
    /// (passes over 32 KB, [`X87_TBZ_REACH`]) the block is translated again without double runs
    /// (`X87_STATIC_RETRIES`) instead of a failed fixup.
    fn x87_f64_fix_tbz(&mut self, at: usize, to: usize) {
        if (to - at) >> 2 >= X87_TBZ_REACH.load(std::sync::atomic::Ordering::Relaxed) {
            self.x87_static_failed = true;
            return;
        }
        self.a.fix_tbz(at, to);
    }

    /// `Config::x87_static`: an m32/m64 store of the FP register `v` with no move to a GPR where
    /// the store needs no ordering and no scaled offset (else through P, as [`Tr::st`]: the
    /// ordered vector stores take X16, which is CS here).
    fn x87_g1_state(&self) -> G1State {
        G1State {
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
            f2: self.f2,
            fop_stale: self.fop_stale,
            prev_fence: self.prev_fence,
            x87z: self.x87z,
        }
    }

    fn x87_g1_save(&self) -> G1Save {
        G1Save {
            st: self.x87_g1_state(),
            f2_nz: self.f2_nz,
            mem_hint: self.mem_hint,
            inl: self.inl,
        }
    }

    fn x87_g1_restore(&mut self, s: &G1Save) {
        let st = s.st;
        self.known = st.known;
        self.nzcv = st.nzcv;
        self.nz_cur = st.nz_cur;
        self.elide = st.elide;
        self.mmx_run = st.mmx_run;
        self.mmx_se = st.mmx_se;
        self.hi_zero = st.hi_zero;
        self.yc = st.yc;
        self.xeq = st.xeq;
        self.gpr_alias = st.gpr_alias;
        self.f2 = st.f2;
        self.fop_stale = st.fop_stale;
        self.prev_fence = st.prev_fence;
        self.x87z = st.x87z;
        self.f2_nz = s.f2_nz;
        self.mem_hint = s.mem_hint;
        self.inl = s.inl;
    }

    /// `Config::x87_g1`: in a pass, what the main loop does before block instruction `q` (a
    /// pending flags record written when `q` does not keep it, the NZCV hand-over); the address
    /// hint dropped (its register may be the pass's).
    fn x87_g1_prologue(&mut self, q: usize, g: &G1Ctx) {
        let (a, i, _) = g.insts[q];
        if !self.f2_keeps(a, q, &i) {
            self.f2_canon();
        }
        self.nz_cur = self.nzcv.take();
        self.mem_hint = None;
    }

    /// `Config::x87_g1`: block instruction `q`, an integer one, translated inside a pass as the
    /// main loop translates it. Anything a pass cannot hold (a fault exit, a link slot, a helper
    /// or a call out, a branch out of the block, a tail) sends the block again without G1.
    /// `Config::x87_neon`: `xit`, a Jcc's exit state: its translation takes exactly one link
    /// slot, whose branch to the exit's stub [`Tr::slot_body`] puts before it.
    fn x87_g1_one(&mut self, q: usize, g: &G1Ctx, xit: Option<usize>) {
        let (a, i, _) = g.insts[q];
        let n0 = (
            self.faults.len(),
            self.slots.len(),
            self.relocs.len(),
            self.nhelpers,
            self.x87_tail.len(),
            self.ind_miss.len(),
            self.nan_slow.len(),
            self.nan_slow2.len(),
            self.inl_miss.len(),
            self.ic_inl_miss.len(),
        );
        let inl = self.inl;
        self.inl = g.inl[q];
        self.ymain = true;
        let w0 = self.a.pos() / 4;
        let x0 = self.x87_xits.len();
        self.x87_xit = xit;
        let p0 = self.one(a, &i, g.live[q], g.elide[q]);
        self.ymain = false;
        self.inl = inl;
        // (the side exit's branch and the slot word after it: no effects of the pass's own)
        let xb = match self.x87_xits[x0..] {
            [] => None,
            [(p, _)] => Some(p / 4),
            _ => {
                self.x87_g1_failed = true;
                None
            }
        };
        if self.x87_xit.take().is_some() || xit.is_some() != xb.is_some() {
            self.x87_g1_failed = true;
        }
        let n1 = (
            self.faults.len(),
            self.slots.len() - xb.is_some() as usize,
            self.relocs.len(),
            self.nhelpers,
            self.x87_tail.len(),
            self.ind_miss.len(),
            self.nan_slow.len(),
            self.nan_slow2.len(),
            self.inl_miss.len(),
            self.ic_inl_miss.len(),
        );
        // (the pass's registers: v16..v31, the state base and FPSR's x30; no call or exit)
        let kills = self.a.code[w0..].iter().enumerate().any(|(n, &w)| {
            let fx = super::super::statemap::effects(w);
            !xb.is_some_and(|b| w0 + n == b || w0 + n == b + 1)
                && (fx.call || fx.exit || fx.v >> 16 != 0 || fx.x & (1 << ST | 1 << FPSR) != 0)
        });
        if n0 != n1 || kills || super::avx::calls_out(&self.a.code, &self.relocs, p0 / 4) {
            self.x87_g1_failed = true;
        }
    }

    /// `Config::x87_neon`: the status word's TOP field (CS) set to the TOP at stack offset
    /// `off` from the entry's. Scratch X17.
    fn x87_f64_cs_top(&mut self, off: i32) {
        let o = off.rem_euclid(8) as u32;
        let t = if o == 0 {
            TOP
        } else {
            self.a.add_imm(false, X17, TOP, o);
            self.a.and_imm(false, X17, X17, 7);
            X17
        };
        self.a.bfi(false, CS, t, 16 + 11, 3);
    }

    fn x87_f64_vst(&mut self, size: u8, v: V, m: &Mem) {
        if self.tso_for(m) != Tso::None || self.uoff(m, size).is_some() {
            self.a.fmov_from_fp(size == 8, P, v);
            self.st(size, P, m);
            return;
        }
        if let Some((b, ix, sh)) = self.reg_offset(m, size) {
            self.a.vstr_reg(size, v, b, ix, sh);
            return;
        }
        let (b, off) = self.access_addr(m);
        self.a.vstur(size, v, b, off);
    }

    /// X17 = C1 (bit 0) of a result FR whose error against the exact one has FE's sign (FE
    /// zero: exact, C1 clear). Scratch AD.
    fn x87_f64_c1(&mut self) {
        self.a.fcmp_zero(true, FE);
        self.a.fmov_from_fp(true, AD, FE);
        self.a.fmov_from_fp(true, X17, FR);
        self.a.eor(true, X17, X17, AD);
        self.a.lsr_imm(true, X17, X17, 63);
        self.a.csel(false, X17, X17, ZR, Cond::Ne);
    }

    /// One variant (24- or 53-bit precision) of a run's first pass, from after the guard to
    /// its branch to the join (`idx`: the run's instructions' indexes in the block; `fwd`: the
    /// run's forward deoptimization points, `Config::x87_static`; `g1`, `g1st`: the integer
    /// instructions' context and where the states are recorded, `Config::x87_g1`).
    #[allow(
        clippy::too_many_arguments,
        reason = "one pass per variant; the G1 context is optional per call"
    )]
    fn x87_f64_pass(
        &mut self,
        pc24: bool,
        run: &[(Kind, Option<Mem>, bool)],
        sim: &Sim,
        (cert, exact, ezone): (Option<(i32, bool)>, bool, bool),
        idx: &[usize],
        g1: Option<G1Ctx>,
        mut g1st: Option<&mut Vec<(usize, G1State)>>,
        fwd: &mut Vec<Fwd>,
        xfwd: &mut Vec<Fwd>,
    ) -> Pass {
        let mut p = Pass::new(cert);
        // (Config::x87_g1: the main loop's region place, set for each instruction the pass
        // translates as it does, and the run's first's again at the end)
        let rg0 = self.rg;
        // (Config::x87_neon: the stack offset whose TOP the status word's TOP field holds)
        let mut cs_off = 0i32;
        // Config::x87_static: stores in place. `fx`: the slot's value is a float (an m32 store
        // of it raises and rounds nothing); `pending`: an operation since the last check may
        // have raised IOC/DZC/OFC/UFC; `committed`: a store is done (failures deoptimize
        // forward from here on); `c1_zero`: the C1 the instruction before leaves is 0 (else
        // CS holds it); `cur`: the stack before the instruction
        let stat = self.cfg.x87_static;
        // Config::x87_static_arith: `post`, the forward deoptimization of the last store's state
        // (every failure after it enters the instruction after it), `snap`, the registers that
        // state needs (a bit per v24..v31), `after_commit`: the instruction before was a store
        let arith_ok = stat && self.cfg.x87_static_arith;
        let (mut post, mut snap, mut after_commit) = (None::<usize>, 0u8, false);
        let mut fx = [false; 8];
        let (mut pending, mut committed, mut c1_zero) = (false, false, true);
        let mut c1_mask = false;
        let mut cur = Sim::new();
        if cert.is_some() && cfg!(debug_assertions) {
            self.host_addr(AD, super::HostSlot::X87RangeEntries);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, AD);
        }
        if ezone && cfg!(debug_assertions) {
            self.host_addr(AD, super::HostSlot::X87NeonZoneEntries);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, AD);
        }
        let mut perm: [V; 8] = std::array::from_fn(|s| 24 + s as V);
        let mut off: i32 = 0;
        let at = |off: i32, i: u32| (off + i as i32).rem_euclid(8) as usize;
        let last = run.len() - 1;
        let last_com = run.iter().rposition(|r| matches!(r.0, Kind::Com { .. }));
        // (C1 of the run's last instruction: computed for a rounding one, else cleared)
        let mut c1_dyn = false;
        let mut store = None;
        // (Config::x87_neon_fcomi: an FCOMI/FUCOMI(P) ran, its FCMP's NZCV in P)
        let mut comi = false;
        // (Config::x87_g1: the last commit was an integer instruction, whose state's stub reads
        // CS, TOP and TAGS from the state)
        let mut post_reload = false;
        // (Config::x87_static_arith: the state after the last commit, entered at block
        // instruction `k`; every failure from here to the next commit takes it)
        macro_rules! new_post {
            ($k:expr) => {{
                let here = self.a.pos();
                if let Some(f) = post {
                    fwd[f].code.1 = here;
                }
                let valid = (0..8)
                    .filter(|&s| cur.slots[s] == Slot::Valid)
                    .fold(0, |v, s| v | 1 << s);
                post = Some(fwd.len());
                fwd.push(Fwd {
                    k: $k,
                    perm,
                    off,
                    dirty: cur.dirty,
                    touched: cur.touched & !((sim.need_valid & valid) | (sim.need_empty & !valid)),
                    valid,
                    mem: 0,
                    c1_zero,
                    c1_mask,
                    cert: cert.is_some(),
                    reload: post_reload,
                    cs_off,
                    code: (here, 0),
                    stub: 0,
                });
                snap = (0..8)
                    .filter(|&s| cur.dirty >> s & 1 != 0)
                    .fold(0, |m, s| m | 1 << (perm[s] - 24));
                if let Some(st) = g1st.as_deref_mut() {
                    st.push(($k, self.x87_g1_state()));
                }
            }};
        }
        for (n, &(kind, m, riprel)) in run.iter().enumerate() {
            let is_last = n == last;
            // (Config::x87_g1: integer instructions follow; C1 of a rounding operation here is
            // computed, as for the run's last, for the commits after it)
            let c1_here = is_last || (n < last && idx[n + 1] > idx[n] + 1);
            // (the pass runs before the main loop reaches this instruction: its memory operand
            // is RIP-relative by its own mark, Tr::mem_addr)
            self.riprel = riprel;
            // (Config::x87_static: after the first store a failure in a load or store
            // deoptimizes forward into its per-op code with the state before it)
            let point = stat && !arith_ok && committed && m.is_some();
            // (after a commit nothing may roll back: an instruction the planner should not have
            // admitted there retranslates the block without double runs; a
            // certified variant checks nothing, so `pending` stays as it is)
            if stat && !arith_ok && committed && (!after_store(kind) || (cert.is_none() && pending))
            {
                self.x87_static_failed = true;
            }
            // (Config::x87_g1: the integer instructions before this one, each a commit: the
            // check of what ran since the last commit, C1 into CS and CS to the state; each
            // instruction through the translator, after the main loop's hand-over, with a
            // forward state after it; CS, TOP and TAGS loaded again after the last)
            if n > 0 && idx[n] > idx[n - 1] + 1 {
                let g = g1.expect("a run with integer instructions has its context");
                if cert.is_none() && pending {
                    // (a store resets `pending`: no store's state is waiting here)
                    if after_commit {
                        self.x87_g1_failed = true;
                    }
                    self.a.mrs_fpsr(FPSR);
                    assert!(self.a.tst_imm(true, FPSR, 0xf));
                    let at = self.a.bcond_fwd(Cond::Ne);
                    p.fail(at);
                    self.a.ubfx(false, X17, FPSR, 4, 1);
                    self.a.orr_lsl(false, CS, CS, X17, 16 + 5);
                    pending = false;
                }
                if c1_zero {
                    self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
                } else if c1_mask {
                    self.a.fmov_from_fp(false, X17, C1_MASK);
                    self.a.bfi(false, CS, X17, 16 + 9, 1);
                }
                (c1_zero, c1_mask) = (false, false);
                // (Config::x87_neon: an FNSTSW in the gap reads the status word stored here: PE
                // as it stands, which a certified variant has only in FPSR.IXC so far, and the
                // TOP the pass has here; a later state's stub and the write-back put their own
                // TOP in again)
                if (idx[n - 1] + 1..idx[n]).any(|q| g.insts[q].1.op == Op::Fnstsw) {
                    if cert.is_some() && !exact {
                        let pe = self.a.tbz_fwd(true, CS, 16 + 5);
                        self.a.mrs_fpsr(FPSR);
                        self.a.ubfx(false, X17, FPSR, 4, 1);
                        self.a.orr_lsl(false, CS, CS, X17, 16 + 5);
                        let here = self.a.pos();
                        self.a.fix_tbz(pe, here);
                    }
                    if off.rem_euclid(8) != cs_off.rem_euclid(8) {
                        self.x87_f64_cs_top(off);
                        cs_off = off;
                    }
                }
                self.a.str_uoff(4, CS, ST, off::X87_CW_SW);
                // (the last commit's state from here on reads CS, TOP and TAGS from the state:
                // the integer code may use their registers; the status word stored here is the
                // commit's, plus what the per-op code writes again on its way back here; every
                // state made in the gap reloads them too)
                post_reload = true;
                if let Some(f) = post {
                    let here = self.a.pos();
                    fwd[f].code.1 = here;
                    post = Some(fwd.len());
                    fwd.push(Fwd {
                        reload: true,
                        c1_zero: false,
                        c1_mask: false,
                        cs_off,
                        code: (here, 0),
                        ..fwd[f]
                    });
                }
                for q in idx[n - 1] + 1..idx[n] {
                    self.rg = g.rg[q];
                    self.x87_g1_prologue(q, &g);
                    // (Config::x87_neon: a Jcc, a side exit: the per-op code closes the x87 zone
                    // before it and opens it again at the next x87 instruction; taken, its stub
                    // writes the state the pass has here (no failure enters its per-op code: no
                    // state of its own); a slot must find no upper half unstored)
                    let xit = (g.insts[q].1.op == Op::Jcc).then(|| {
                        let valid = (0..8)
                            .filter(|&s| cur.slots[s] == Slot::Valid)
                            .fold(0, |v, s| v | 1 << s);
                        xfwd.push(Fwd {
                            k: q,
                            perm,
                            off,
                            dirty: cur.dirty,
                            touched: cur.touched
                                & !((sim.need_valid & valid) | (sim.need_empty & !valid)),
                            valid,
                            mem: 0,
                            c1_zero: false,
                            c1_mask: false,
                            cert: cert.is_some(),
                            reload: true,
                            cs_off,
                            code: (0, 0),
                            stub: 0,
                        });
                        xfwd.len() - 1
                    });
                    if xit.is_some() {
                        self.x87z = false;
                        if self.yc.has_dirty() {
                            self.x87_g1_failed = true;
                            break;
                        }
                    } else if after_commit {
                        new_post!(q);
                    }
                    p.to = post;
                    self.x87_g1_one(q, &g, xit);
                    committed = true;
                    after_commit = true;
                    post_reload = true;
                }
                self.rg = g.rg[idx[n]];
                self.x87_g1_prologue(idx[n], &g);
                self.x87z = true;
                // (the x87 code from here is this instruction's: its bounds entry, as the
                // run's first)
                self.bounds.push((self.a.pos() as u32, g.insts[idx[n]].0));
                self.a.ldr_uoff(4, CS, ST, off::X87_CW_SW);
                self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
                self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
            } else if n > 0
                && let Some(g) = g1
            {
                self.rg = g.rg[idx[n]];
                self.x87_g1_prologue(idx[n], &g);
            }
            if after_commit {
                new_post!(idx[n]);
                after_commit = false;
            }
            p.to = post;
            if arith_ok && committed {
                match rename(kind, &cur, sim.need_valid, &perm, snap) {
                    Ok(Some((s, f, rmw))) => {
                        if rmw {
                            self.a.fmov_d(perm[f], perm[s]);
                        }
                        perm.swap(s, f);
                    }
                    Ok(None) => {}
                    Err(s) => {
                        // (no free slot: the value the state keeps in the slot's register,
                        // that of the state's slot `t`, goes to the ST array and the slot is
                        // written in place; failures after the STR take a copy of the state
                        // that reads `t` from memory, the state's own row covers the STR so
                        // its rows stay contiguous)
                        let f = post.expect("a store's state holds the register");
                        let t = (0..8)
                            .find(|&t| {
                                (fwd[f].dirty & !fwd[f].mem) >> t & 1 != 0
                                    && fwd[f].perm[t] == perm[s]
                            })
                            .expect("the state's slot in the register");
                        self.a.add_imm(true, AD, ST, ST_OFF);
                        if t == 0 {
                            self.a.vstr_reg(8, perm[s], AD, TOP, true);
                        } else {
                            self.a.add_imm(false, X17, TOP, t as u32);
                            self.a.and_imm(false, X17, X17, 7);
                            self.a.vstr_reg(8, perm[s], AD, X17, true);
                        }
                        fwd[f].code.1 = self.a.pos();
                        snap &= !(1 << (perm[s] - 24));
                        post = Some(fwd.len());
                        p.to = post;
                        fwd.push(Fwd {
                            mem: fwd[f].mem | 1 << t,
                            code: (self.a.pos(), 0),
                            ..fwd[f]
                        });
                        X87_STATIC_SPILLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            if point {
                p.to = Some(fwd.len());
                let valid = (0..8)
                    .filter(|&s| cur.slots[s] == Slot::Valid)
                    .fold(0, |v, s| v | 1 << s);
                fwd.push(Fwd {
                    k: idx[n],
                    perm,
                    off,
                    dirty: cur.dirty,
                    touched: cur.touched & !((sim.need_valid & valid) | (sim.need_empty & !valid)),
                    valid,
                    mem: 0,
                    c1_zero,
                    c1_mask,
                    cert: cert.is_some(),
                    reload: false,
                    cs_off,
                    code: (self.a.pos(), 0),
                    stub: 0,
                });
            }
            c1_zero = true;
            c1_mask = false;
            match kind {
                Kind::LdF(b) | Kind::LdI(b) => {
                    off -= 1;
                    let v = perm[at(off, 0)];
                    fx[at(off, 0)] = matches!(kind, Kind::LdF(4) | Kind::LdI(2));
                    self.x87_f64_load(
                        b,
                        matches!(kind, Kind::LdI(_)),
                        &m.unwrap(),
                        v,
                        pc24,
                        &mut p,
                    );
                }
                Kind::Const(one) => {
                    off -= 1;
                    let v = perm[at(off, 0)];
                    fx[at(off, 0)] = true;
                    if one {
                        self.a.fmov_d_imm(v, 0x70);
                    } else {
                        self.a.fmov_to_fp(true, v, ZR);
                    }
                }
                Kind::LdSt(i) => {
                    let src = perm[at(off, i)];
                    let f = fx[at(off, i)];
                    off -= 1;
                    fx[at(off, 0)] = f;
                    self.a.fmov_d(perm[at(off, 0)], src);
                }
                Kind::StSt(i, pop) => {
                    if i & 7 != 0 {
                        fx[at(off, i)] = fx[at(off, 0)];
                        self.a.fmov_d(perm[at(off, i)], perm[at(off, 0)]);
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::Fxch(i) => {
                    perm.swap(at(off, 0), at(off, i));
                    fx.swap(at(off, 0), at(off, i));
                }
                Kind::Sign(neg) => {
                    let v = perm[at(off, 0)];
                    if neg {
                        self.a.fneg_d(v, v);
                    } else {
                        self.a.fabs_d(v, v);
                    }
                }
                Kind::Arith {
                    kind: op,
                    dst,
                    src,
                    pop,
                } => {
                    let y = match src {
                        ArSrc::St(i) => perm[at(off, i)],
                        ArSrc::Mem(b) => {
                            self.x87_f64_load(b, false, &m.unwrap(), FB, pc24, &mut p);
                            FB
                        }
                        ArSrc::MemI(b) => {
                            self.x87_f64_load(b, true, &m.unwrap(), FB, pc24, &mut p);
                            FB
                        }
                    };
                    let x = perm[at(off, dst)];
                    fx[at(off, dst)] = false;
                    pending = true;
                    let (a, b) = if matches!(op, 5 | 7) { (y, x) } else { (x, y) };
                    if cert.is_some() && op > 5 {
                        // (`Config::x87_range`: a zero divisor rolls back before the division,
                        // or deoptimizes forward after a store)
                        self.a.fcmp_zero(true, b);
                        let at = self.a.bcond_fwd(Cond::Eq);
                        p.fail(at);
                    }
                    let r = if c1_here { FR } else { x };
                    match op {
                        0 => self.a.fadd_s(true, r, a, b),
                        1 => self.a.fmul_s(true, r, a, b),
                        4 | 5 => self.a.fsub_s(true, r, a, b),
                        _ => self.a.fdiv_s(true, r, a, b),
                    }
                    if c1_here {
                        // the error-free transform of the last operation, for C1 (as
                        // translate/x87.rs `arith`): TwoSum, or the FMA residual
                        match op {
                            0 | 4 | 5 => {
                                let yy = if op == 0 {
                                    b
                                } else {
                                    self.a.fneg_d(FT, b);
                                    FT
                                };
                                self.a.fsub_s(true, FE, FR, a);
                                self.a.fsub_s(true, FU, FR, FE);
                                self.a.fsub_s(true, FU, a, FU);
                                self.a.fsub_s(true, FE, yy, FE);
                                self.a.fadd_s(true, FE, FU, FE);
                            }
                            1 => self.a.fnmsub_d(FE, a, b, FR),
                            _ => {
                                self.a.fmsub_d(FE, FR, b, a);
                                self.a.fmov_from_fp(true, AD, b);
                                self.a.and_imm(true, AD, AD, 1 << 63);
                                self.a.fmov_from_fp(true, X17, FE);
                                self.a.eor(true, X17, X17, AD);
                                self.a.fmov_to_fp(true, FE, X17);
                            }
                        }
                        self.x87_f64_round(pc24, x);
                        c1_dyn |= is_last;
                        c1_zero = false;
                    } else if pc24 {
                        self.a.fcvt_sd(FT, x);
                        self.a.fcvt_ds(x, FT);
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::Sqrt => {
                    let x = perm[at(off, 0)];
                    fx[at(off, 0)] = false;
                    pending = true;
                    if cert.is_some() {
                        // (`Config::x87_range`: a negative operand rolls back first, or
                        // deoptimizes forward after a store)
                        self.a.fcmp_zero(true, x);
                        let at = self.a.bcond_fwd(Cond::Mi);
                        p.fail(at);
                    }
                    if c1_here {
                        self.a.fsqrt_s(true, FR, x);
                        self.a.fmsub_d(FE, FR, FR, x);
                        self.x87_f64_round(pc24, x);
                        c1_dyn |= is_last;
                        c1_zero = false;
                    } else {
                        self.a.fsqrt_s(true, x, x);
                        if pc24 {
                            self.a.fcvt_sd(FT, x);
                            self.a.fcvt_ds(x, FT);
                        }
                    }
                }
                Kind::Com { src, pops, .. } => {
                    let y = match src {
                        ArSrc::St(i) => perm[at(off, i)],
                        ArSrc::Mem(b) => {
                            self.x87_f64_load(b, false, &m.unwrap(), FB, pc24, &mut p);
                            FB
                        }
                        ArSrc::MemI(b) => {
                            self.x87_f64_load(b, true, &m.unwrap(), FB, pc24, &mut p);
                            FB
                        }
                    };
                    // (Config::x87_static_arith: every compare, a later store's state holds it)
                    if Some(n) == last_com || arith_ok {
                        // C3/C2/C0 = 000 (>), 001 (<), 100 (=), C1 cleared (no NaN gets here
                        // without IOC)
                        self.a.fcmp_s(true, perm[at(off, 0)], y);
                        self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
                        self.a.and(false, CS, CS, X17);
                        self.a.cset(false, X17, Cond::Mi);
                        self.a.bfi(false, CS, X17, 16 + 8, 1);
                        self.a.cset(false, X17, Cond::Eq);
                        self.a.bfi(false, CS, X17, 16 + 14, 1);
                    }
                    off += pops as i32;
                }
                Kind::ComI { n: i, pop, .. } => {
                    // (finite, not kept: the guard's and every operation's, so ordered, no IE
                    // or DE; the flags are written at the end, after the check, and NZCV goes
                    // back there for the Jcc after the run. Unordered all the same, which
                    // the write-back cannot express: the per-op code)
                    self.a.fcmp_s(true, perm[at(off, 0)], perm[at(off, i)]);
                    let un = self.a.bcond_fwd(Cond::Vs);
                    p.fail(un);
                    self.a.mrs_nzcv(P);
                    comi = true;
                    if g1.is_some() {
                        self.known = Some((MATERIALIZED, 0));
                        self.nzcv = Some(NZ_FCMP);
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::StF(b, pop) if stat => {
                    let s = at(off, 0);
                    let v = perm[s];
                    // (a float just loaded: P still has its bits, which are the store's)
                    let raw = b == 4
                        && n > 0
                        && idx[n] == idx[n - 1] + 1
                        && matches!(run[n - 1], (Kind::LdF(4), Some(_), _));
                    // (the register the value is stored from; None: P)
                    let mut src = None;
                    if b == 8 {
                        src = Some(v);
                    } else if !raw {
                        if cert.is_some_and(|c| c.1) && !fx[s] {
                            // (as below; a float needs no test)
                            self.a.fmov_from_fp(true, AD, v);
                            self.a.ubfx(true, X17, AD, 52, 11);
                            self.a.sub_imm(false, X17, X17, 1023 - 126);
                            self.a.cmp_imm(false, X17, 253);
                            let at = self.a.bcond_fwd(Cond::Hs);
                            p.cold.push(Cold {
                                at,
                                bits: AD,
                                sf: true,
                                back: self.a.pos(),
                                to: p.to,
                            });
                        }
                        self.a.fcvt_sd(FB, v);
                        src = Some(FB);
                    }
                    // the check before the commit, of what the run computed since the last one
                    // and of this FCVT (`Config::x87_range`: none); PE |= IXC after the store
                    // (a fault on it sees PE as before the FST), as a forward
                    // deoptimization later writes the status word as it stands
                    let fold = cert.is_none() && (pending || (b == 4 && !fx[s]));
                    if fold {
                        self.a.mrs_fpsr(FPSR);
                        assert!(self.a.tst_imm(true, FPSR, 0xf));
                        let at = self.a.bcond_fwd(Cond::Ne);
                        p.fail(at);
                        pending = false;
                    }
                    self.riprel = riprel;
                    match src {
                        Some(x) => self.x87_f64_vst(b, x, &m.unwrap()),
                        None => self.st(b, P, &m.unwrap()),
                    }
                    if fold {
                        self.a.ubfx(false, X17, FPSR, 4, 1);
                        self.a.orr_lsl(false, CS, CS, X17, 16 + 5);
                    }
                    committed = true;
                    after_commit = arith_ok;
                    post_reload = false;
                    // C1 (rounded up in magnitude) after the store, so that a fault on it sees
                    // the C1 before it; only where the run's end or a later failure reads it
                    // (a load or store next: review 2 M3; Config::x87_static_arith: anything
                    // after it, every failure up to the next store deoptimizes to this state)
                    // (FACGT raises IOC for a NaN, and none gets here: a certified variant holds
                    // none, the others checked FPSR before the store; Config::x87_static_arith:
                    // only the stubs of this store's state read C1, from C1_MASK)
                    if b == 4 && !fx[s] && (is_last || arith_ok || run[n + 1].1.is_some()) {
                        self.a.fcvt_ds(FE, FB);
                        if arith_ok && !is_last {
                            self.a.facgt_s(true, C1_MASK, FE, v);
                            c1_mask = true;
                        } else {
                            self.a.facgt_s(true, FT, FE, v);
                            self.a.fmov_from_fp(false, X17, FT);
                            self.a.bfi(false, CS, X17, 16 + 9, 1);
                        }
                        c1_zero = false;
                        c1_dyn |= is_last;
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::StF(b, pop) => {
                    let v = perm[at(off, 0)];
                    if b == 8 {
                        self.a.fmov_from_fp(true, P, v);
                    } else {
                        if cert.is_some_and(|c| c.1) {
                            // (`Config::x87_range`: exponent -126..=126, a normal float the
                            // FCVT cannot round to 2^128; or zero; else the rollback)
                            self.a.fmov_from_fp(true, AD, v);
                            self.a.ubfx(true, X17, AD, 52, 11);
                            self.a.sub_imm(false, X17, X17, 1023 - 126);
                            self.a.cmp_imm(false, X17, 253);
                            let at = self.a.bcond_fwd(Cond::Hs);
                            p.cold.push(Cold {
                                at,
                                bits: AD,
                                sf: true,
                                back: self.a.pos(),
                                to: None,
                            });
                        }
                        // rounded to nearest (overflow and tiny results: OFC/UFC); C1 when
                        // rounded up in magnitude
                        self.a.fcvt_sd(FB, v);
                        self.a.fmov_from_fp(false, P, FB);
                        self.a.fcvt_ds(FE, FB);
                        self.a.fabs_d(FT, FE);
                        self.a.fabs_d(FU, v);
                        self.a.fcmp_s(true, FT, FU);
                        self.a.cset(false, X17, Cond::Gt);
                        self.a.bfi(false, CS, X17, 16 + 9, 1);
                        c1_dyn = true;
                    }
                    store = Some((b, m.unwrap(), riprel));
                    if pop {
                        off += 1;
                    }
                }
                _ => unreachable!("x87 f64: unplanned form"),
            }
            if point {
                fwd.last_mut().expect("this point").code.1 = self.a.pos();
            }
            cur.step(kind);
            // (Config::x87_g1: what the main loop's translation of this instruction leaves in the
            // translation state, so the integer instructions after it start as they do there)
            if let Some(g) = g1 {
                let i = &g.insts[idx[n]].1;
                self.elide = g.elide[idx[n]];
                self.prev_fence = false;
                let keeps = super::avx::keeps_ycache(i)
                    || self.cfg.ycache_loop && super::avx::keeps_ycache_more(i);
                if !keeps {
                    self.yc.forget();
                }
                self.yc.end();
            }
        }
        // (the last store's state covers the run's code up to its end)
        if let Some(f) = post {
            fwd[f].code.1 = self.a.pos();
        }
        debug_assert_eq!(off, sim.off);
        // the one check, before anything is written (`Config::x87_range`: none, the window
        // proved there is nothing to check); Config::x87_static: before the end, when anything
        // since the last store's check could have raised (never after a commit), else FPSR
        // read again for PE
        if cert.is_none() && !exact {
            self.a.mrs_fpsr(FPSR);
            if !stat || pending {
                if committed && !arith_ok {
                    self.x87_static_failed = true;
                }
                assert!(self.a.tst_imm(true, FPSR, 0xf));
                let at = self.a.bcond_fwd(Cond::Ne);
                p.fail(at);
            }
        }
        if let Some((b, m, riprel)) = store {
            self.riprel = riprel;
            self.st(b, P, &m);
        }
        if self.cfg.x87_pc64 && !self.cfg.x87_reduced {
            self.x87_f64_clear_kept(sim.dirty);
        }
        // the write-back: every slot written (its last value, also when popped since), the
        // tags, TOP, the status word
        self.a.add_imm(true, AD, ST, ST_OFF);
        for s in 0..8 {
            if sim.dirty >> s & 1 == 0 {
                continue;
            }
            if s == 0 {
                self.a.vstr_reg(8, perm[0], AD, TOP, true);
            } else {
                self.a.add_imm(false, X17, TOP, s as u32);
                self.a.and_imm(false, X17, X17, 7);
                self.a.vstr_reg(8, perm[s], AD, X17, true);
            }
        }
        let valid: u8 = (0..8)
            .filter(|&s| sim.slots[s] == Slot::Valid)
            .fold(0, |m, s| m | 1 << s);
        // (Config::x87_static: only the tags that can have changed)
        let touched = if stat {
            tag_changes(sim, valid)
        } else {
            sim.touched
        };
        let (set, clear) = (touched & valid, touched & !valid);
        for (bits, on) in [(clear, false), (set, true)] {
            if bits == 0 {
                continue;
            }
            // (slot bits rotated by TOP to physical registers)
            self.a.mov_imm(false, X17, bits as u64 * 0x101);
            self.a.lslv(false, X17, X17, TOP);
            self.a.ubfx(false, X17, X17, 8, 8);
            if on {
                self.a.orr(false, TAGS, TAGS, X17);
            } else {
                self.a.bic(false, TAGS, TAGS, X17);
            }
        }
        if touched != 0 {
            self.a.str_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        }
        if off.rem_euclid(8) != 0 {
            self.a.add_imm(false, X17, TOP, off.rem_euclid(8) as u32);
            self.a.and_imm(false, X17, X17, 7);
            self.a.str_uoff(4, X17, ST, off::X87 + x87off::TOP);
            self.a.bfi(false, CS, X17, 16 + 11, 3);
        } else if cs_off.rem_euclid(8) != 0 {
            self.a.bfi(false, CS, TOP, 16 + 11, 3);
        }
        self.rg = rg0;
        if !c1_dyn {
            self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
        }
        // PE: sticky, set by an inexact operation (the entry allowed SW.PE clear only with
        // FPSR.IXC clear; `Config::x87_range`: FPSR read here only then; Config::x87_static:
        // an exact run sets none)
        if !exact {
            let pe_set = cert.map(|_| self.a.tbz_fwd(true, CS, 16 + 5));
            if pe_set.is_some() {
                self.a.mrs_fpsr(FPSR);
            }
            self.a.ubfx(false, X17, FPSR, 4, 1);
            self.a.orr_lsl(false, CS, CS, X17, 16 + 5);
            if let Some(t) = pe_set {
                let here = self.a.pos();
                self.a.fix_tbz(t, here);
            }
        }
        self.a.str_uoff(4, CS, ST, off::X87_CW_SW);
        if comi {
            // RFLAGS as the per-op code leaves it: CF = N and ZF = Z of the compare (ordered:
            // an unordered one failed above), PF, OF, SF and AF clear; then the compare's NZCV
            // again (the check's TST clobbered it). (`after_comi`: nothing after the compare
            // stores, so P still holds its NZCV here)
            assert!(store.is_none(), "an x87 run stores after its FCOMI");
            self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
            self.a.mov_imm(true, AD, crate::state::fl::ARITH);
            self.a.bic(true, X17, X17, AD);
            self.a.orr_lsr(true, X17, X17, P, 31);
            self.a.ubfx(true, AD, P, 30, 1);
            self.a.orr_lsl(true, X17, X17, AD, 6);
            self.a.str_uoff(8, X17, ST, off::RFLAGS);
            self.a.movz(true, FOP, MATERIALIZED as u32, 0);
            self.fop_stale = false;
            self.a.msr_nzcv(P);
        }
        self.x87_f64_count_join();
        p.join = self.a.pos();
        self.a.e(0x1400_0000);
        p
    }

    /// `Config::x87_count_joins`: [`X87_F64_JOINS`] bumped (flags untouched). Scratch AD, X17.
    fn x87_f64_count_join(&mut self) {
        if self.cfg.x87_count_joins {
            self.a.mov_imm(true, AD, X87_F64_JOINS.as_ptr() as u64);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, AD);
        }
    }

    /// `Config::x87_pc64`: the kept 80-bit values of the slots `dirty` (relative to TOP) dropped,
    /// as the per-op code's writes do. Scratch AD, X17.
    fn x87_f64_clear_kept(&mut self, dirty: u8) {
        if dirty == 0 {
            return;
        }
        self.a.mov_imm(false, X17, dirty as u64 * 0x101);
        self.a.lslv(false, X17, X17, TOP);
        self.a.ubfx(false, X17, X17, 8, 8);
        self.a.orr_lsl(false, X17, X17, X17, 8);
        self.a.ldr_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
        self.a.bic(false, AD, AD, X17);
        self.a.str_uoff(4, AD, ST, off::X87 + x87off::EXACT_MASK);
    }

    /// `Config::x87_pc64`: the run's first pass under 64-bit precision (docs/designs/
    /// x86-x87-fast.md). Values are doubles; a tracked one (`Val::Tr`) is the exact result of
    /// exact operands rounded to 53 bits, its residual in `P64_E`. An arithmetic that consumes a
    /// tracked value needs its residual zero (else the rollback); an m32 store
    /// of one is x87's (RN24 of RN64 of the exact value) unless the double is a 24-bit midpoint,
    /// a float itself or below 2^-126 with a nonzero residual; the last compare when the
    /// doubles differ by more
    /// than twice the residuals (or are equal and exact). Uncertain cases roll back. The
    /// write-back gives every slot left tracked its 64-bit result (`Tr::pc64_keep`: the 80-bit
    /// value kept, as the per-op code keeps it), the last arithmetic's last for its C1.
    fn x87_f64_pass64(
        &mut self,
        run: &[(Kind, Option<Mem>, bool)],
        sim: &Sim,
        steps: &[P64Step],
        keep: &[(usize, usize)],
    ) -> Pass {
        let mut p = Pass::new(None);
        let mut perm: [V; 8] = std::array::from_fn(|s| 24 + s as V);
        let mut off: i32 = 0;
        let at = |off: i32, i: u32| (off + i as i32).rem_euclid(8) as usize;
        let last = run.len() - 1;
        let last_com = run.iter().rposition(|r| matches!(r.0, Kind::Com { .. }));
        if cfg!(debug_assertions) {
            self.host_addr(AD, super::HostSlot::X87Pc64Entries);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, AD);
        }
        let mut c1_store = false;
        let mut store = None;
        for (n, (&(kind, m, riprel), step)) in run.iter().zip(steps).enumerate() {
            self.riprel = riprel;
            for &e in &step.checks {
                self.a.fcmp_zero(true, P64_E[e]);
                p.rb.push(self.a.bcond_fwd(Cond::Ne));
            }
            match kind {
                Kind::LdF(b) | Kind::LdI(b) => {
                    off -= 1;
                    let v = perm[at(off, 0)];
                    self.x87_f64_load(
                        b,
                        matches!(kind, Kind::LdI(_)),
                        &m.unwrap(),
                        v,
                        false,
                        &mut p,
                    );
                }
                Kind::Const(one) => {
                    off -= 1;
                    let v = perm[at(off, 0)];
                    if one {
                        self.a.fmov_d_imm(v, 0x70);
                    } else {
                        self.a.fmov_to_fp(true, v, ZR);
                    }
                }
                Kind::LdSt(i) => {
                    let src = perm[at(off, i)];
                    off -= 1;
                    self.a.fmov_d(perm[at(off, 0)], src);
                }
                Kind::StSt(i, pop) => {
                    if i & 7 != 0 {
                        self.a.fmov_d(perm[at(off, i)], perm[at(off, 0)]);
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::Fxch(i) => perm.swap(at(off, 0), at(off, i)),
                Kind::Sign(neg) => {
                    let v = perm[at(off, 0)];
                    if neg {
                        self.a.fneg_d(v, v);
                    } else {
                        self.a.fabs_d(v, v);
                    }
                }
                Kind::Arith {
                    kind: op,
                    dst,
                    src,
                    pop,
                } => {
                    let y = match src {
                        ArSrc::St(i) => perm[at(off, i)],
                        ArSrc::Mem(b) => {
                            self.x87_f64_load(b, false, &m.unwrap(), FB, false, &mut p);
                            FB
                        }
                        ArSrc::MemI(b) => {
                            self.x87_f64_load(b, true, &m.unwrap(), FB, false, &mut p);
                            FB
                        }
                    };
                    let x = perm[at(off, dst)];
                    let (a, b) = if op == 5 { (y, x) } else { (x, y) };
                    match step.res {
                        // exact in both formats (a product of narrow operands)
                        None => self.a.fmul_s(true, x, a, b),
                        Some(e) => {
                            let ev = P64_E[e];
                            match op {
                                0 | 4 | 5 => {
                                    let yy = if op == 0 {
                                        self.a.fadd_s(true, FR, a, b);
                                        b
                                    } else {
                                        self.a.fsub_s(true, FR, a, b);
                                        self.a.fneg_d(FT, b);
                                        FT
                                    };
                                    self.a.fsub_s(true, ev, FR, a);
                                    self.a.fsub_s(true, FU, FR, ev);
                                    self.a.fsub_s(true, FU, a, FU);
                                    self.a.fsub_s(true, ev, yy, ev);
                                    self.a.fadd_s(true, ev, FU, ev);
                                }
                                _ => {
                                    self.a.fmul_s(true, FR, a, b);
                                    self.a.fnmsub_d(ev, a, b, FR);
                                }
                            }
                            self.a.fmov_d(x, FR);
                        }
                    }
                    if pop {
                        off += 1;
                    }
                }
                Kind::Com { src, pops, .. } => {
                    let y = match src {
                        ArSrc::St(i) => perm[at(off, i)],
                        ArSrc::Mem(b) => {
                            self.x87_f64_load(b, false, &m.unwrap(), FB, false, &mut p);
                            FB
                        }
                        ArSrc::MemI(b) => {
                            self.x87_f64_load(b, true, &m.unwrap(), FB, false, &mut p);
                            FB
                        }
                    };
                    if Some(n) == last_com {
                        let x = perm[at(off, 0)];
                        if !step.cert.is_empty() {
                            // E = 2 * sum |residual| * (1 + 2^-40) (the bound's own rounding);
                            // certain when E is zero or |x - y| > E
                            for (j, &e) in step.cert.iter().enumerate() {
                                if j == 0 {
                                    self.a.fabs_d(FT, P64_E[e]);
                                } else {
                                    self.a.fabs_d(FU, P64_E[e]);
                                    self.a.fadd_s(true, FT, FT, FU);
                                }
                            }
                            self.a.fcmp_zero(true, FT);
                            let exact = self.a.bcond_fwd(Cond::Eq);
                            self.a
                                .mov_imm(true, X17, (2.0f64 * (1.0 + 2f64.powi(-40))).to_bits());
                            self.a.fmov_to_fp(true, FU, X17);
                            self.a.fmul_s(true, FT, FT, FU);
                            self.a.fsub_s(true, FU, x, y);
                            self.a.fabs_d(FU, FU);
                            self.a.fcmp_s(true, FU, FT);
                            p.rb.push(self.a.bcond_fwd(Cond::Ls));
                            let here = self.a.pos();
                            self.a.fix_bcond(exact, here);
                        }
                        // C3/C2/C0 = 000 (>), 001 (<), 100 (=), C1 cleared
                        self.a.fcmp_s(true, x, y);
                        self.a.mov_imm(false, X17, !(0x4700u64 << 16) & 0xffff_ffff);
                        self.a.and(false, CS, CS, X17);
                        self.a.cset(false, X17, Cond::Mi);
                        self.a.bfi(false, CS, X17, 16 + 8, 1);
                        self.a.cset(false, X17, Cond::Eq);
                        self.a.bfi(false, CS, X17, 16 + 14, 1);
                    }
                    off += pops as i32;
                }
                Kind::StF(b, pop) => {
                    let v = perm[at(off, 0)];
                    let cert = step.cert.first().map(|&e| P64_E[e]);
                    if b == 8 {
                        self.a.fmov_from_fp(true, P, v);
                    } else {
                        if let Some(ev) = cert {
                            // inexact: RN24(RN64(exact)) = RN24(double) unless the double is a
                            // 24-bit midpoint (RN64 can be one only then), a float (C1, UE) or
                            // below 2^-126 (UE, the subnormal grid)
                            self.a.fcmp_zero(true, ev);
                            let exact = self.a.bcond_fwd(Cond::Eq);
                            self.a.fmov_from_fp(true, X17, v);
                            assert!(self.a.tst_imm(true, X17, 0x0fff_ffff));
                            p.rb.push(self.a.bcond_fwd(Cond::Eq));
                            self.a.ubfx(true, X17, X17, 52, 11);
                            self.a.cmp_imm(false, X17, 1023 - 126);
                            p.rb.push(self.a.bcond_fwd(Cond::Lo));
                            let here = self.a.pos();
                            self.a.fix_bcond(exact, here);
                        }
                        self.a.fcvt_sd(FB, v);
                        self.a.fmov_from_fp(false, P, FB);
                        if n == last {
                            // C1: rounded up in magnitude against x87's value, which lies on
                            // the double's side of the float (or is the double)
                            self.a.fcvt_ds(FE, FB);
                            self.a.fabs_d(FT, FE);
                            self.a.fabs_d(FU, v);
                            self.a.fcmp_s(true, FT, FU);
                            self.a.cset(false, X17, Cond::Gt);
                            self.a.fmov_to_fp(false, FB, X17);
                            c1_store = true;
                        }
                    }
                    store = Some((b, m.unwrap(), riprel));
                    if pop {
                        off += 1;
                    }
                }
                _ => unreachable!("x87 f64 pc64: unplanned form"),
            }
        }
        debug_assert_eq!(off, sim.off);
        // the slots left tracked: Tr::pc64_keep's slow cases tested here, before anything is
        // written (its own branches to the rollback then never fire after the store): the
        // double's exponent field in 64..=0x7fd (no tiny result, no carry out of the range) and
        // the residual's at least the double's - 1085 (its scaling exact)
        for &(s, e) in keep {
            self.a.fcmp_zero(true, P64_E[e]);
            let exact = self.a.bcond_fwd(Cond::Eq);
            self.a.fmov_from_fp(true, X17, perm[s]);
            self.a.ubfx(true, X17, X17, 52, 11);
            self.a.sub_imm(false, AD, X17, 64);
            self.a.cmp_imm(false, AD, 0x7fd - 64);
            p.rb.push(self.a.bcond_fwd(Cond::Hi));
            self.a.fmov_from_fp(true, AD, P64_E[e]);
            self.a.ubfx(true, AD, AD, 52, 11);
            self.a.add_imm(false, AD, AD, 1085);
            self.a.cmp(false, AD, X17);
            p.rb.push(self.a.bcond_fwd(Cond::Lo));
            let here = self.a.pos();
            self.a.fix_bcond(exact, here);
        }
        // the check, before anything is written
        self.a.mrs_fpsr(FPSR);
        assert!(self.a.tst_imm(true, FPSR, 0xf));
        p.rb.push(self.a.bcond_fwd(Cond::Ne));
        if let Some((b, m, riprel)) = store {
            self.riprel = riprel;
            self.st(b, P, &m);
        }
        self.x87_f64_clear_kept(sim.dirty);
        // C1 from the last instruction: a last arithmetic's 64-bit rounding (kept last; cleared
        // just before it, so an exact result leaves it clear), a last m32 store's below, else
        // clear (the other slots' roundings set it too)
        let c1_keep = matches!(run[last].0, Kind::Arith { .. })
            && steps[last].slot.is_some()
            && keep.last().map(|k| k.0) == steps[last].slot;
        let mut slow = super::x87::Slow::new();
        for (j, &(s, e)) in keep.iter().enumerate() {
            if c1_keep && j + 1 == keep.len() {
                self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
            }
            self.a.fcmp_zero(true, P64_E[e]);
            let exact = self.a.bcond_fwd(Cond::Eq);
            self.a.fmov_d(FR, perm[s]);
            self.a.fmov_d(FE, P64_E[e]);
            self.pc64_keep(s as u32, false, &mut slow);
            self.a.fmov_d(perm[s], FR);
            let here = self.a.pos();
            self.a.fix_bcond(exact, here);
        }
        debug_assert!(!slow.has_cold());
        p.rb.extend(std::mem::take(&mut slow.b19));
        if !slow.b14.is_empty() {
            let over = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            for t in std::mem::take(&mut slow.b14) {
                self.a.fix_tbz(t, here);
            }
            p.rb.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(over, here);
        }
        if !c1_keep {
            self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
        }
        if c1_store {
            self.a.fmov_from_fp(false, X17, FB);
            self.a.bfi(false, CS, X17, 16 + 9, 1);
        }
        // the write-back as the other variants'
        self.a.add_imm(true, AD, ST, ST_OFF);
        for s in 0..8 {
            if sim.dirty >> s & 1 == 0 {
                continue;
            }
            if s == 0 {
                self.a.vstr_reg(8, perm[0], AD, TOP, true);
            } else {
                self.a.add_imm(false, X17, TOP, s as u32);
                self.a.and_imm(false, X17, X17, 7);
                self.a.vstr_reg(8, perm[s], AD, X17, true);
            }
        }
        let valid: u8 = (0..8)
            .filter(|&s| sim.slots[s] == Slot::Valid)
            .fold(0, |m, s| m | 1 << s);
        let (set, clear) = (sim.touched & valid, sim.touched & !valid);
        for (bits, on) in [(clear, false), (set, true)] {
            if bits == 0 {
                continue;
            }
            self.a.mov_imm(false, X17, bits as u64 * 0x101);
            self.a.lslv(false, X17, X17, TOP);
            self.a.ubfx(false, X17, X17, 8, 8);
            if on {
                self.a.orr(false, TAGS, TAGS, X17);
            } else {
                self.a.bic(false, TAGS, TAGS, X17);
            }
        }
        if sim.touched != 0 {
            self.a.str_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        }
        if off.rem_euclid(8) != 0 {
            self.a.add_imm(false, X17, TOP, off.rem_euclid(8) as u32);
            self.a.and_imm(false, X17, X17, 7);
            self.a.str_uoff(4, X17, ST, off::X87 + x87off::TOP);
            self.a.bfi(false, CS, X17, 16 + 11, 3);
        }
        self.a.str_uoff(4, CS, ST, off::X87_CW_SW);
        self.x87_f64_count_join();
        p.join = self.a.pos();
        self.a.e(0x1400_0000);
        p
    }

    /// The last operation's result FR (FE: its error's sign) rounded by the precision and
    /// stored to `x`, C1 into the status word. Under 24-bit precision FT = FR rounded to
    /// single; the double rounding is innocuous (53 >= 2 * 24 + 2), and the direction of the
    /// final rounding is FT's against FR when they differ, else FE's.
    fn x87_f64_round(&mut self, pc24: bool, x: V) {
        if pc24 {
            self.a.fcvt_sd(FT, FR);
            self.a.fcvt_ds(FT, FT);
            self.a.fcmp_s(true, FT, FR);
            let same = self.a.bcond_fwd(Cond::Eq);
            self.a.fabs_d(FU, FT);
            self.a.fabs_d(FA, FR);
            self.a.fcmp_s(true, FU, FA);
            self.a.cset(false, X17, Cond::Gt);
            let done = self.a.bcond_fwd(Cond::Al);
            let here = self.a.pos();
            self.a.fix_bcond(same, here);
            self.x87_f64_c1();
            let here = self.a.pos();
            self.a.fix_bcond(done, here);
            self.a.fmov_d(x, FT);
        } else {
            self.x87_f64_c1();
            self.a.fmov_d(x, FR);
        }
        self.a.bfi(false, CS, X17, 16 + 9, 1);
    }

    /// (`finish`) Each run's out-of-line edges and rollback: FPSR as it was at the entry, then
    /// the per-op code.
    pub(super) fn x87_f64_stubs(&mut self) {
        let mut done = std::mem::take(&mut self.x87_f64_done);
        for d in &mut done {
            let f0 = self.x87_static_failed;
            self.x87_f64_stubs_one(d);
            if self.x87_static_failed && !f0 && d.neon != (0, 0) {
                self.x87_neon_failed = true;
            }
        }
        self.x87_f64_done = done;
    }

    /// [`Tr::x87_f64_stubs`] of one run.
    fn x87_f64_stubs_one(&mut self, d: &mut Done) {
        if !d.skip.is_empty() {
            let here = self.a.pos();
            for &p in &d.skip {
                self.a.fix_bcond(p, here);
            }
            self.host_addr(X16, super::HostSlot::X87F64Skips);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, X16);
            let from = self.a.pos();
            self.a.b(from, d.slow);
        }
        let mut to_rb = std::mem::take(&mut d.rb);
        let mut to_fwd = std::mem::take(&mut d.fwd_br);
        for c in &d.cold {
            let here = self.a.pos();
            self.a.fix_bcond(c.at, here);
            self.a.lsl_imm(c.sf, X17, c.bits, 1);
            let at = self.a.cbz_fwd(c.sf, true, X17);
            match c.to {
                Some(f) => to_fwd.push((at, f)),
                None => to_rb.push(at),
            }
            let from = self.a.pos();
            self.a.b(from, c.back);
        }
        // Config::x87_static: each forward deoptimization writes the state the pass has
        // before its instruction (the slots written so far, the tags, TOP, the status word
        // with C1 as that instruction finds it), FPSR without the failed operation's
        // IOC/DZC/OFC/UFC (a certified variant raised none: its IXC goes into PE here),
        // and enters the instruction's per-op code
        for (fi, f) in d.fwd.iter_mut().enumerate() {
            let stub = self.a.pos();
            for &(p, g) in &to_fwd {
                if g == fi {
                    self.a.fix_bcond(p, stub);
                }
            }
            f.stub = stub;
            self.x87_f64_write(f, d.exact);
            self.host_addr(X16, super::HostSlot::X87StaticForwardDeopts);
            self.a.mov_imm(true, X17, 1);
            self.a.ldopal(8, 0, X17, ZR, X16);
            let to = d.labels.iter().find(|l| l.0 == f.k);
            if to.is_none() {
                self.x87_static_failed = true;
            }
            // (Config::x87_neon: an instruction after a run's Jcc and before its next x87
            // one runs outside the x87 zone in the per-op code; Config::x87_neon_zone: the
            // pass ran outside it, and the per-op code is in it everywhere else)
            if to.is_some_and(|l| l.2 == d.ezone) {
                let k = self.a.tag(cause::FPCR);
                self.x87_zone_body(d.ezone);
                self.a.untag(k);
            }
            let from = self.a.pos();
            self.a.b(from, to.map_or(d.slow, |l| l.1));
        }
        // Config::x87_neon: each side exit taken writes the state the pass has at its Jcc,
        // leaves the x87 zone as the per-op code does before the Jcc and goes back to the
        // slot (the run's code before it is all committed: nothing runs again)
        for &(p, x) in &d.xbr {
            let stub = self.a.pos();
            self.a.patch(p, a64::b_word(p, stub));
            self.x87_f64_write(&d.xfwd[x], d.exact);
            if cfg!(debug_assertions) {
                self.host_addr(X16, super::HostSlot::X87NeonSideExits);
                self.a.mov_imm(true, X17, 1);
                self.a.ldopal(8, 0, X17, ZR, X16);
            }
            // (Config::x87_neon_zone: the pass never opened it)
            if !d.ezone {
                let k = self.a.tag(cause::FPCR);
                self.x87_zone_body(false);
                self.a.untag(k);
            }
            let from = self.a.pos();
            self.a.b(from, p + 4);
            // (the slot's target finds the guest flags where the exit path left them: host
            // NZCV, PF in x14, AF in x6 (FLAGS-CONTRACT); stub_fpcr, the zone
            // close's BL, sets no flag and writes x16, x17 and x30 alone)
            debug_assert!(
                self.a.code[stub / 4..].iter().all(|&w| {
                    let fx = super::super::statemap::effects(w);
                    a64::is_bl(w) || (!fx.nzcv && fx.x & (1 << 6 | 1 << 7 | 1 << 13 | 1 << 14) == 0)
                }),
                "an x87 side exit's stub sets flags or writes x6, x7, x13 or x14"
            );
        }
        let stub = self.a.pos();
        for p in to_rb {
            self.a.fix_bcond(p, stub);
        }
        self.host_addr(X16, super::HostSlot::X87F64Rollbacks);
        self.a.mov_imm(true, X17, 1);
        self.a.ldopal(8, 0, X17, ZR, X16);
        // (Config::x87_static: an exact run saved none and raised nothing)
        if !d.exact {
            self.a.ldr_uoff(8, X17, a64::SP, SAVE_FPSR);
            // (all ones: Config::x87_range's pass read no FPSR, nothing to put back)
            let kept = d.certified.then(|| self.a.tbz_fwd(true, X17, 63));
            self.a.msr_fpsr(X17);
            if let Some(t) = kept {
                let here = self.a.pos();
                self.a.fix_tbz(t, here);
            }
        }
        let from = self.a.pos();
        self.a.b(from, d.slow);
        d.stub = stub;
    }

    /// A forward state's (or a side exit's) x87 state written: the slots written so far, the
    /// tags, TOP, the status word with C1 as its instruction finds it, FPSR without the failed
    /// operation's IOC/DZC/OFC/UFC (a certified variant raised none: its IXC goes into PE here).
    fn x87_f64_write(&mut self, f: &Fwd, exact: bool) {
        if f.reload {
            self.a.ldr_uoff(4, CS, ST, off::X87_CW_SW);
            self.a.ldr_uoff(4, TOP, ST, off::X87 + x87off::TOP);
            self.a.ldr_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        }
        self.a.add_imm(true, AD, ST, ST_OFF);
        for s in 0..8 {
            if (f.dirty & !f.mem) >> s & 1 == 0 {
                continue;
            }
            if s == 0 {
                self.a.vstr_reg(8, f.perm[0], AD, TOP, true);
            } else {
                self.a.add_imm(false, X17, TOP, s as u32);
                self.a.and_imm(false, X17, X17, 7);
                self.a.vstr_reg(8, f.perm[s], AD, X17, true);
            }
        }
        let (set, clear) = (f.touched & f.valid, f.touched & !f.valid);
        for (bits, on) in [(clear, false), (set, true)] {
            if bits == 0 {
                continue;
            }
            self.a.mov_imm(false, X17, bits as u64 * 0x101);
            self.a.lslv(false, X17, X17, TOP);
            self.a.ubfx(false, X17, X17, 8, 8);
            if on {
                self.a.orr(false, TAGS, TAGS, X17);
            } else {
                self.a.bic(false, TAGS, TAGS, X17);
            }
        }
        if f.touched != 0 {
            self.a.str_uoff(4, TAGS, ST, off::X87 + x87off::TAGS);
        }
        if f.off.rem_euclid(8) != 0 {
            self.a.add_imm(false, X17, TOP, f.off.rem_euclid(8) as u32);
            self.a.and_imm(false, X17, X17, 7);
            self.a.str_uoff(4, X17, ST, off::X87 + x87off::TOP);
            self.a.bfi(false, CS, X17, 16 + 11, 3);
        } else if f.cs_off.rem_euclid(8) != 0 {
            // (Config::x87_neon: an FNSTSW's gap put its TOP into the status word)
            self.a.bfi(false, CS, TOP, 16 + 11, 3);
        }
        if f.c1_zero {
            self.a.and_imm(false, CS, CS, !SW_C1 & 0xffff_ffff);
        } else if f.c1_mask {
            self.a.fmov_from_fp(false, X17, C1_MASK);
            self.a.bfi(false, CS, X17, 16 + 9, 1);
        }
        // (an exact run raised nothing)
        if !exact {
            self.a.mrs_fpsr(X17);
            if f.cert {
                self.a.ubfx(false, X17, X17, 4, 1);
                self.a.orr_lsl(false, CS, CS, X17, 16 + 5);
            } else {
                assert!(self.a.and_imm(true, X17, X17, !0xf));
                self.a.msr_fpsr(X17);
            }
        }
        self.a.str_uoff(4, CS, ST, off::X87_CW_SW);
        if self.cfg.x87_pc64 && !self.cfg.x87_reduced {
            self.x87_f64_clear_kept(f.dirty);
        }
    }
}
