//! Region lowering (block XO1 prototype, docs/designs/x86-opt-tier.md 4): a region's nodes as
//! AArch64, each node once per state it is entered with (lazy basic block versioning,
//! Chevalier-Boisvert and Feeley, ECOOP 2015). The state is the RSP offset folded into the
//! addressing (x15 + delta = RSP), what produced the live flags, the stack slots this region
//! stored, and the cached base + index of the last address. Guest registers stay in tier 1's
//! homes and are written in program order.
//!
//! Flags are records: the producing operation and where its operands can still be found
//! (registers, constants, sums). A consumer gets NZCV from the producer's own flag-setting
//! instruction, or a compare rebuilt from the record, or a CBZ on the result; nothing is
//! written for flags nobody reads. An exit to tier 1 writes tier 1's lazy form (x13, x14, x6,
//! x7 and the RFLAGS word) and RSP in a cold stub ending in a link slot, and only for flags
//! live there. A register a live record names is copied to a free lazy-flag register before
//! it is overwritten.
//!
//! Calls are inlined, their return-address stores kept; a return whose slot this region
//! stored with nothing in between that could have changed it costs nothing, other returns,
//! indirect calls and indirect jumps are guarded on the targets the profile saw. SSE runs
//! (straight-line SSE instructions writing XMM registers) keep the XMM registers they read
//! before writing in temporaries until the run ends, and with Config::exact_nan screen their
//! arithmetic results for NaNs once: a NaN anywhere sends the run back to tier 1 from its first
//! instruction, which computes the x86 NaN exactly (without it, as tier 1's per-op checks, no
//! screen: VMMATE_X86_NAN_HW, the compatibility mode's NaNs are x86's).

use super::Map;
use super::region::{NONE, Region};
use crate::decode::{FpOp, FpTy, Inst, Mem, NO_REG, Op, Operand, Pi, Rep, Seg};
use crate::flags::{
    ADC, ADD, DEC, INC, LOGIC, MATERIALIZED, NZCV, NZCV_OP, SAR, SBB, SHL, SHR, SUB,
};
use crate::interp::Fault;
use crate::jit::a64::{self, Asm, Cond, R, V, ZR};
use crate::jit::{
    EXIT_FAULT, EXIT_LINK, FOP, FRES, FS1, FS2, GP, HostSlot, SMC_STEP, ST, TBL, Tso, fault_code,
    translate, xcopy,
};
use crate::state::{fl, off};

const X9: R = 9;
const X10: R = 10;
const X11: R = 11;
/// Holds base + (index << scale) of the last indexed address (St::ad).
const AD: R = 12;
const X16: R = 16;
const X17: R = 17;
/// The region's head address, set on entry: guest addresses near it are one ADD away.
const BASE: R = 30;
const RSP: R = 15;
const LAZY: [R; 4] = [FOP, FRES, FS1, FS2];
const ARITH: u64 = fl::ARITH;
/// Versions of one join node before the region gives up on it.
const MAX_VERSIONS: u32 = 6;
/// SSE run temporaries v16..v29, the NaN screen's accumulator v30 and its scratch v31.
const VT0: V = 16;
const VTN: V = 30;
const VACC: V = 30;
const VSCR: V = 31;
/// Longest SSE run.
const MAX_RUN: usize = 24;

fn gp(n: u8) -> R {
    GP[n as usize]
}

fn mask(size: u8) -> u64 {
    crate::flags::size_mask(size as u64)
}

/// A register a flag record may name: a guest home or a lazy-flag register (not a scratch).
fn stable(r: R) -> bool {
    !matches!(r, X9 | X10 | X11 | AD | X16 | X17 | BASE | ZR)
}

pub(super) struct Out {
    pub code: Vec<u32>,
    pub hashed: Vec<(u64, u8)>,
    pub hash: u64,
    /// Branches to tier 1's stubs: (byte offset, BL, absolute target).
    pub relocs: Vec<(u32, bool, usize)>,
    pub lo: u64,
    pub end: u64,
    pub bounds: Vec<(u32, u64)>,
    pub ninsts: usize,
    pub notes: String,
    /// Deopt records: (byte offset of a guest memory access, byte offset of its deopt stub),
    /// in code order (Jit::t2_deopt_at).
    pub deopt: Vec<(u32, u32)>,
    /// Call-outs' continuations (Config::t2func_callout): (byte offset of its leading NOP, byte
    /// offset of its dispatch exit), as tier 1's Block::conts.
    pub conts: Vec<(u32, u32)>,
}

/// What the compiler needs from the translator, read under its lock (Jit::t2_prepare; the
/// compile runs without it): the switches, the stubs, the tier-1 head block's code, and the
/// flags tier 1 reads at each address an exit of the region may go to (others: all).
pub(super) struct Env {
    pub link: bool,
    pub exact_de: bool,
    pub exit: usize,
    pub helper: usize,
    pub carrier_dyn: usize,
    /// The indirect stub (x16 = the guest target): a frame exit's ring miss and an indirect
    /// call-out's table miss go there, as tier 1's.
    pub indirect: usize,
    pub t1_head: usize,
    pub live: Map<u64, u64>,
    /// The guest bytes `live` was decided from ([lo, hi) runs, Jit::live_in): the region is
    /// dropped when they change (Block::ahead).
    pub ahead: Vec<(u64, u64)>,
    /// Their bytes' hash when `live` was read (`ahead_hash`): compared again at install.
    pub ahead_hash: Option<u64>,
    /// 32-bit code (an i386 guest, Config::tier2_i386): 32-bit addresses, 4-byte stack words.
    pub bits32: bool,
    /// The translator's switches, for the flags a fault site reads (`translate::flag_rw_faults`:
    /// every flag under Config::fault_flags, so a guest fault's deopt stub writes them all).
    pub cfg: crate::jit::Config,
    /// The region's execution counters (C_N u64s, mod.rs tier2_counts), else 0: none emitted.
    pub counters: u64,
}

/// Execution counter kinds (Env::counters): entries, then exits by where they leave.
pub(super) const C_ENTRY: usize = 0;
const C_HEAD: usize = 1;
const C_BRANCH: usize = 2;
const C_GUARD: usize = 3;
const C_ALIGN: usize = 4;
const C_RUN: usize = 5;
const C_SAFE: usize = 6;
const C_CONT: usize = 7;
const C_RET: usize = 8;
const C_RET_MISS: usize = 9;
const C_ICALL: usize = 10;
pub(super) const C_N: usize = 11;
pub(super) const C_NAMES: [&str; C_N] = [
    "entries",
    "exits to the head",
    "branch exits",
    "guard misses",
    "alignment exits",
    "SSE run exits",
    "safe-point exits",
    "continuations entered",
    "frame returns",
    "frame return misses",
    "indirect call-outs",
];

/// Why a region could not be compiled, and the node to leave out next time (None: give up).
pub(super) struct Fail {
    pub node: Option<u32>,
    pub why: &'static str,
}

/// Fail::why of a RET (32-bit code) that was taken as forwarded, with no exit of its own, and
/// is not: the region is compiled again with that RET guarded (compile's `guard`).
pub(super) const RET_GUARD: &str = "RET not forwarded";

/// Fail::why under Config::t2_ret_fwd: a join kept a return-address slot that a later edge into
/// it does not bring: the region is compiled again with slots forgotten at joins (compile's
/// `ret_join` false).
pub(super) const RET_JOIN: &str = "return slot not known at a join";

/// Fail::why of a region whose code passed a short branch's reach (TBZ 32 KiB, B.cond and CBZ
/// 1 MiB, from its main code into its cold code).
pub(super) const REACH: &str = "host code past a branch's reach";

/// Config::t2_poll: where a loop header's safe-point check goes (L::poll_plan).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Poll {
    /// Not a loop header.
    No,
    /// At the header's start (as without the switch).
    Header,
    /// On each back edge into it, at the end of its source (L::latch).
    Latch,
    /// None: every path around each of its loops passes another check.
    Covered,
}

/// Instructions the region compiler may lower (the profile records the others as stops); in
/// 32-bit code (`bits32`) also 32-bit addresses, FS (the TEB) and LEAVE (x86-t2-i386.md 2).
pub(super) fn supported(i: &Inst, bits32: bool) -> bool {
    if i.lock || i.rep != Rep::None || i.vex != 0 {
        return false;
    }
    for o in &i.ops {
        match o {
            Operand::Mem(m) if bits32 && m.seg == Seg::Gs => return false,
            Operand::Mem(m) if !bits32 && (m.seg != Seg::None || m.addr32) => return false,
            Operand::High8(_) | Operand::Mmx(_) => return false,
            _ => {}
        }
    }
    if bits32 && i.op == Op::Leave {
        return true;
    }
    matches!(
        i.op,
        Op::Mov
            | Op::Movzx
            | Op::Movsx
            | Op::Movsxd
            | Op::Lea
            | Op::Add
            | Op::Or
            | Op::Adc
            | Op::Sbb
            | Op::And
            | Op::Sub
            | Op::Xor
            | Op::Cmp
            | Op::Test
            | Op::Inc
            | Op::Dec
            | Op::Not
            | Op::Imul
            | Op::Shl
            | Op::Shr
            | Op::Sar
            | Op::Rol
            | Op::Ror
            | Op::Push
            | Op::Pop
            | Op::Call
            | Op::CallInd
            | Op::Ret
            | Op::Jmp
            | Op::JmpInd
            | Op::Jcc
            | Op::Setcc
            | Op::Cmov
            | Op::Nop
            | Op::Fwait
            | Op::MovX { .. }
            | Op::Movss
            | Op::Shufps
            | Op::Fp(
                FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div,
                FpTy::Ps | FpTy::Ss
            )
            | Op::Pi(Pi::Xor | Pi::And | Pi::Or | Pi::AndN)
    )
}

/// An SSE instruction that may be part of a run (writes an XMM register, stores nothing).
fn run_ok(i: &Inst) -> bool {
    let x = |o: &Operand| matches!(o, Operand::Xmm(_));
    match i.op {
        Op::MovX { .. } | Op::Movss => x(&i.ops[0]),
        Op::Fp(_, FpTy::Ps) | Op::Shufps | Op::Pi(_) => x(&i.ops[0]),
        Op::Fp(_, FpTy::Ss) => x(&i.ops[0]),
        _ => false,
    }
}

/// XMM registers an SSE run instruction reads and writes (bit masks).
fn xmm_rw(i: &Inst) -> (u32, u32) {
    let b = |o: &Operand| match o {
        Operand::Xmm(x) => 1u32 << x,
        _ => 0,
    };
    let (d, s) = (b(&i.ops[0]), b(&i.ops[1]));
    match i.op {
        // a load, or a full copy
        Op::MovX { .. } => (s, d),
        // from memory: the whole register; between registers: lane 0 only
        Op::Movss => (if s != 0 { s | d } else { 0 }, d),
        Op::Pi(Pi::Xor) if d == s => (0, d),
        _ => (d | s, d),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Src {
    R(R),
    I(i64),
}

/// Where a value a flag record needs is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Loc {
    /// Not kept (a consumer or an exit needing it fails the compilation).
    Na,
    R(R),
    I(u64),
    Add(R, Src),
    Sub(R, Src),
    And(R, Src),
}

/// A flag producer in tier 1's lazy terms (crate::flags): kind, size, result and operands.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Rec {
    node: u32,
    kind: u64,
    size: u8,
    res: Loc,
    s1: Loc,
    s2: Loc,
}

/// Where CF is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Cf {
    /// The producer's (ADD, SUB, LOGIC).
    Rec(Rec),
    /// In the host C flag: true, C = CF; false, C = !CF (after a subtraction).
    Host(bool),
    /// 0 or 1 in a register.
    Reg(R),
    /// Bit b of a register.
    Bit(R, u8),
    /// Bit 0 of tier 1's RFLAGS word (helper_save_cf stored it there: the region's entry flags).
    Word,
    Zero,
}

/// The guest flags.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Fs {
    /// None is live.
    Dead,
    /// As tier 1's lazy registers and RFLAGS word hold them (region entry).
    Canon,
    Lazy(Rec),
    /// INC/DEC: CF from before.
    IncDec(Rec, Cf),
    /// Only CF is live.
    CfOnly(Cf),
    /// ROL/ROR: CF and OF from the result in res, the others from base.
    Rot {
        base: Rec,
        res: R,
        rol: bool,
        size: u8,
    },
}

/// What host C holds after the instruction that set NZCV for a record.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Cs {
    Cf,
    NotCf,
    /// A logical operation: C = V = 0.
    Zero,
    /// INC/DEC (C means nothing).
    Junk,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Imm(u64),
    Reg(R),
}

#[derive(Clone, PartialEq, Debug)]
struct St {
    delta: i64,
    fl: Fs,
    /// NZCV holds this record's flags.
    nz: Option<(Rec, Cs)>,
    /// Stack slots this region stored: (offset from x15, size, value).
    slots: Vec<(i64, u8, Slot)>,
    /// AD = base + (index << scale) (guest register numbers; base 4 = x15).
    ad: Option<(u8, u8, u8)>,
    /// 32-bit code: EBP = x15 + this (`mov ebp, esp`; x86-t2-i386.md 2.4).
    fp: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    node: u32,
    delta: i64,
    fl: Fs,
    /// The version it continues (a node with one predecessor), else NONE.
    from: u32,
}

struct Ver {
    node: u32,
    st: St,
    pos: Option<usize>,
    fix: Vec<usize>,
}

enum Test {
    C(Cond),
    /// True iff (r != 0) == nz.
    Z {
        nz: bool,
        sf: bool,
        r: R,
    },
}

/// An XMM register's value inside an SSE run: in full, with lane 0 replaced by lane.
#[derive(Clone, Copy, PartialEq, Debug)]
struct XLoc {
    full: V,
    lane: Option<V>,
}

struct Run {
    start: u32,
    ren: u32,
    cur: [XLoc; 16],
    next_t: V,
    /// Arithmetic results not yet in the screen: (register, all four lanes).
    pending: Vec<(V, bool)>,
    acc: bool,
    /// The exit to the run's first instruction (cold offset), made on first use.
    back: Option<usize>,
    /// The deopt stub of the run's accesses: the state at the run's first instruction (cold
    /// offset; deopt_stub).
    deopt: usize,
}

/// Whether branch word w at `at` reaches `to` ([`retarget`]'s field: B imm26, TBZ imm14,
/// B.cond and CBZ imm19).
fn reaches(w: u32, at: usize, to: usize) -> bool {
    let d = (to as i64 - at as i64) >> 2;
    let bits = if w & 0x7c00_0000 == 0x1400_0000 {
        25
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        13
    } else {
        18
    };
    (-(1 << bits)..1 << bits).contains(&d)
}

fn retarget(w: u32, at: usize, to: usize) -> u32 {
    let d = (to as i64 - at as i64) >> 2;
    if w & 0x7c00_0000 == 0x1400_0000 {
        debug_assert!((-(1 << 25)..1 << 25).contains(&d));
        (w & 0xfc00_0000) | (d as u32 & 0x03ff_ffff)
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        debug_assert!((-(1 << 13)..1 << 13).contains(&d));
        (w & 0xfff8_001f) | (d as u32 & 0x3fff) << 5
    } else {
        debug_assert!((-(1 << 18)..1 << 18).contains(&d));
        (w & 0xff00_001f) | (d as u32 & 0x7ffff) << 5
    }
}

fn loc_refs(l: Loc, v: &mut Vec<R>) {
    match l {
        Loc::R(r) => v.push(r),
        Loc::Add(r, s) | Loc::Sub(r, s) | Loc::And(r, s) => {
            v.push(r);
            if let Src::R(x) = s {
                v.push(x);
            }
        }
        Loc::Na | Loc::I(_) => {}
    }
}

fn rec_refs(r: &Rec, v: &mut Vec<R>) {
    loc_refs(r.res, v);
    loc_refs(r.s1, v);
    loc_refs(r.s2, v);
}

fn cf_refs(c: &Cf, v: &mut Vec<R>) {
    match c {
        Cf::Rec(r) => rec_refs(r, v),
        Cf::Reg(r) | Cf::Bit(r, _) => v.push(*r),
        Cf::Host(_) | Cf::Word | Cf::Zero => {}
    }
}

fn fs_refs(f: &Fs) -> Vec<R> {
    let mut v = Vec::new();
    match f {
        Fs::Lazy(r) => rec_refs(r, &mut v),
        Fs::IncDec(r, c) => {
            rec_refs(r, &mut v);
            cf_refs(c, &mut v);
        }
        Fs::CfOnly(c) => cf_refs(c, &mut v),
        Fs::Rot { base, res, .. } => {
            rec_refs(base, &mut v);
            v.push(*res);
        }
        Fs::Dead | Fs::Canon => {}
    }
    v
}

fn sub_r(r: R, a: R, b: R) -> R {
    if r == a { b } else { r }
}

fn sub_loc(l: Loc, a: R, b: R) -> Loc {
    let s = |x: Src| match x {
        Src::R(r) => Src::R(sub_r(r, a, b)),
        i => i,
    };
    match l {
        Loc::R(r) => Loc::R(sub_r(r, a, b)),
        Loc::Add(r, x) => Loc::Add(sub_r(r, a, b), s(x)),
        Loc::Sub(r, x) => Loc::Sub(sub_r(r, a, b), s(x)),
        Loc::And(r, x) => Loc::And(sub_r(r, a, b), s(x)),
        o => o,
    }
}

fn sub_rec(r: Rec, a: R, b: R) -> Rec {
    Rec {
        res: sub_loc(r.res, a, b),
        s1: sub_loc(r.s1, a, b),
        s2: sub_loc(r.s2, a, b),
        ..r
    }
}

fn sub_cf(c: Cf, a: R, b: R) -> Cf {
    match c {
        Cf::Rec(r) => Cf::Rec(sub_rec(r, a, b)),
        Cf::Reg(r) => Cf::Reg(sub_r(r, a, b)),
        Cf::Bit(r, k) => Cf::Bit(sub_r(r, a, b), k),
        o => o,
    }
}

fn sub_fs(f: Fs, a: R, b: R) -> Fs {
    match f {
        Fs::Lazy(r) => Fs::Lazy(sub_rec(r, a, b)),
        Fs::IncDec(r, c) => Fs::IncDec(sub_rec(r, a, b), sub_cf(c, a, b)),
        Fs::CfOnly(c) => Fs::CfOnly(sub_cf(c, a, b)),
        Fs::Rot {
            base,
            res,
            rol,
            size,
        } => Fs::Rot {
            base: sub_rec(base, a, b),
            res: sub_r(res, a, b),
            rol,
            size,
        },
        o => o,
    }
}

fn host_cf(f: &Fs) -> Option<bool> {
    match f {
        Fs::IncDec(_, Cf::Host(s)) | Fs::CfOnly(Cf::Host(s)) => Some(*s),
        _ => None,
    }
}

/// Compile the region r: the guest bytes checked against what was profiled, flag liveness,
/// the SSE runs, then the versions from the head.
/// `guard` (32-bit code): the RET nodes that may leave through a guard; the others are
/// compiled as forwarded (the region stored their slot), with no exit and so none of tier 1's
/// flag liveness there (every flag, in 32-bit code), and fail with RET_GUARD when they are not.
/// 64-bit code takes every RET as guarded.
pub(super) fn compile(env: &Env, r: &Region, guard: &[bool], ret_join: bool) -> Result<Out, Fail> {
    let give_up = |why| Fail { node: None, why };
    if r.order.is_empty() {
        return Err(give_up("nothing to compile"));
    }
    let mut hashed: Vec<(u64, u8)> = r.order.iter().map(|&n| (r.rip(n), r.inst(n).len)).collect();
    hashed.sort_unstable();
    hashed.dedup();
    let hash = translate::rehash(&hashed).ok_or(give_up("guest code unreadable"))?;
    for &n in &r.order {
        let (rip, i) = (r.rip(n), r.inst(n));
        let mut b = [0u8; 16];
        let len = i.len as usize;
        if !xcopy::copy(&mut b[..len], rip)
            || crate::decode::decode_mode(&b[..len], rip, env.bits32).ok() != Some(*i)
        {
            return Err(give_up("guest code changed"));
        }
    }
    let fp = r.order.iter().any(|&n| matches!(r.inst(n).op, Op::Fp(..)));
    if fp {
        let m = r.p.mxcsr;
        // exceptions masked; DAZ and FTZ both or neither (tier 1's fast path too)
        if m & 0x1f80 != 0x1f80 || (m >> 6) & 1 != (m >> 15) & 1 || env.exact_de {
            return Err(give_up("MXCSR mode"));
        }
    }
    let nn = r.p.nodes.len();
    let mut l = L {
        env,
        r,
        guard,
        a: Asm::new(),
        c: Asm::new(),
        in_cold: false,
        carried: false,
        to_cold: Vec::new(),
        relocs: Vec::new(),
        cold_relocs: Vec::new(),
        bounds: Vec::new(),
        vers: Vec::new(),
        keys: Map::default(),
        nver: vec![0; nn],
        queue: Vec::new(),
        live_in: vec![0; nn],
        live_out: vec![0; nn],
        rw: vec![(0, 0); nn],
        run_start: vec![None; nn],
        run_last: vec![false; nn],
        run_member: vec![false; nn],
        run: None,
        poll: Vec::new(),
        latch: Vec::new(),
        latch_done: false,
        ret_join: ret_join && env.cfg.t2_ret_fwd,
        st: St {
            delta: 0,
            fl: Fs::Canon,
            nz: None,
            slots: Vec::new(),
            ad: None,
            fp: None,
        },
        cur: 0,
        cur_ver: NONE,
        keep: 0,
        exit_checked: false,
        n_exits: 0,
        n_guards: 0,
        n_fwd: 0,
        n_rescue: 0,
        n_screens: 0,
        n_live_misses: 0,
        ins_pos: 0,
        ins_st: St {
            delta: 0,
            fl: Fs::Canon,
            nz: None,
            slots: Vec::new(),
            ad: None,
            fp: None,
        },
        ins_stub: None,
        deopts: Vec::new(),
        fp: false,
        conts: Vec::new(),
    };
    // (a branch past its reach is recorded, and the region given up below)
    l.a.soft_reach = Some(1 << 18);
    l.c.soft_reach = Some(1 << 18);
    l.liveness();
    l.runs();
    if env.cfg.t2_poll {
        l.poll_plan();
    }
    l.emit(fp)?;
    let main = l.a.code.len() * 4;
    if l.a.lost_reach
        || l.c.lost_reach
        || l.to_cold
            .iter()
            .any(|&(p, c)| !reaches(l.a.code[p / 4], p, main + c))
    {
        return Err(give_up(REACH));
    }
    let mut code = std::mem::take(&mut l.a.code);
    for &(p, c) in &l.to_cold {
        code[p / 4] = retarget(code[p / 4], p, main + c);
    }
    code.extend_from_slice(&l.c.code);
    let mut relocs = std::mem::take(&mut l.relocs);
    relocs.extend(
        l.cold_relocs
            .iter()
            .map(|&(p, bl, t)| (p + main as u32, bl, t)),
    );
    let deopt = l
        .deopts
        .iter()
        .map(|&(p, c)| (p as u32, (main + c) as u32))
        .collect();
    let lo = hashed[0].0;
    let end = hashed
        .iter()
        .map(|&(a, n)| a + n as u64)
        .max()
        .unwrap_or(lo);
    let conts = l
        .conts
        .iter()
        .map(|&(p, c)| (p as u32, (main + c) as u32))
        .collect();
    let notes = format!(
        "{} versions, {} exits, {} guards, {} returns forwarded, {} SSE screens, {} flag copies, {} exit liveness misses",
        l.vers.len(),
        l.n_exits,
        l.n_guards,
        l.n_fwd,
        l.n_screens,
        l.n_rescue,
        l.n_live_misses
    );
    Ok(Out {
        code,
        hashed,
        hash,
        relocs,
        lo,
        end,
        bounds: std::mem::take(&mut l.bounds),
        ninsts: r.order.len(),
        notes,
        deopt,
        conts,
    })
}

struct L<'a, 'p> {
    env: &'a Env,
    r: &'a Region<'p>,
    guard: &'a [bool],
    /// Main code, and the cold stubs appended after it.
    a: Asm,
    c: Asm,
    in_cold: bool,
    /// NZCV-CARRIER: the entry flags in host NZCV alone (before the entry's save).
    carried: bool,
    /// Main-code branches to cold offsets.
    to_cold: Vec<(usize, usize)>,
    relocs: Vec<(u32, bool, usize)>,
    cold_relocs: Vec<(u32, bool, usize)>,
    bounds: Vec<(u32, u64)>,
    vers: Vec<Ver>,
    keys: Map<Key, u32>,
    nver: Vec<u32>,
    queue: Vec<u32>,
    live_in: Vec<u64>,
    live_out: Vec<u64>,
    rw: Vec<(u64, u64)>,
    /// An SSE run starts at the node: the XMM registers it renames.
    run_start: Vec<Option<u32>>,
    run_last: Vec<bool>,
    /// The node is in an SSE run.
    run_member: Vec<bool>,
    run: Option<Run>,
    /// Config::t2_poll: each node's check as a loop header (empty: the switch is off), and the
    /// back edges (source, header) whose source ends with the check (Poll::Latch).
    poll: Vec<Poll>,
    latch: Vec<(u32, u32)>,
    /// The current instruction made its back edges' check (Self::jcc).
    latch_done: bool,
    /// Config::t2_ret_fwd for this attempt: return-address slots survive joins.
    ret_join: bool,
    st: St,
    cur: u32,
    cur_ver: u32,
    /// Flags live after the current instruction that it does not write.
    keep: u64,
    /// The current branch's loop exits are checked (Self::jcc), so Self::to adds none.
    exit_checked: bool,
    n_exits: u32,
    n_guards: u32,
    n_fwd: u32,
    n_rescue: u32,
    n_screens: u32,
    /// Exit addresses Env::live does not have (all flags taken as live there).
    n_live_misses: u32,
    /// The current instruction's first main-code word, the state there, and its deopt stub
    /// (made at its first guest memory access; fault_point).
    ins_pos: usize,
    ins_st: St,
    ins_stub: Option<usize>,
    /// (main-code offset of a guest memory access, cold offset of its deopt stub).
    deopts: Vec<(usize, usize)>,
    /// The region runs SSE arithmetic under the MXCSR mode it was specialized on (checked at
    /// its entry and after each call-out).
    fp: bool,
    /// Call-outs' continuations: (main-code offset of the NOP, cold offset of its exit).
    conts: Vec<(usize, usize)>,
}

impl L<'_, '_> {
    fn fail(&self, why: &'static str) -> Fail {
        Fail {
            node: Some(self.cur),
            why,
        }
    }

    fn inst(&self) -> &Inst {
        self.r.inst(self.cur)
    }

    fn rip(&self) -> u64 {
        self.r.rip(self.cur)
    }

    fn next_rip(&self) -> u64 {
        self.rip() + self.inst().len as u64
    }

    fn head(&self) -> u64 {
        self.r.rip(0)
    }

    /// The inline context entered by a call to return address ra from context c.
    fn ctx_call(&self, c: u32, ra: u64) -> Option<u32> {
        let mut v = self.r.p.ctxs[c as usize].clone();
        v.push(ra);
        self.r.p.ctx_ids.get(&v).copied()
    }

    /// A RET at node n may leave through its guard (compile's `guard`).
    fn ret_guarded(&self, n: u32) -> bool {
        !self.env.bits32 || self.guard[n as usize]
    }

    /// The context a direct CALL i to return address ra enters from context c: in 32-bit code
    /// `call $+5` (the address-of-self idiom, `call 1f; 1: pop %ebx`) is a push in c, as the
    /// profile records it.
    fn call_ctx(&self, c: u32, i: &Inst, ra: u64) -> Option<u32> {
        if self.env.bits32 && i.target == ra {
            return Some(c);
        }
        self.ctx_call(c, ra)
    }

    /// A return from context c: (the context returned to, the return address).
    fn ctx_ret(&self, c: u32) -> Option<(u32, u64)> {
        let v = &self.r.p.ctxs[c as usize];
        let ra = *v.last()?;
        let up = self.r.p.ctx_ids.get(&v[..v.len() - 1]).copied()?;
        Some((up, ra))
    }

    fn exit_live(&mut self, rip: u64) -> u64 {
        match self.env.live.get(&rip) {
            Some(&m) => m & ARITH,
            None => {
                self.n_live_misses += 1;
                ARITH
            }
        }
    }

    /// Flags live into and out of every node: successors in the region, tier 1's look-ahead at
    /// exits, and at an instruction whose guard may fail also what tier 1 reads there (the exit
    /// is to it: every flag at a RET under Config::x64_flags_calls, nothing at a 64-bit RET under
    /// the ABI rule, every flag at an indirect jump). Under Config::fault_flags an instruction
    /// that can fault reads every flag, as in tier 1: its deopt stub (or its exit) then writes
    /// the guest's flags at the fault, which the exception's context shows.
    fn liveness(&mut self) {
        let order = self.r.order.clone();
        for &n in &order {
            self.rw[n as usize] = translate::flag_rw_faults(self.r.inst(n), &self.env.cfg);
        }
        loop {
            let mut changed = false;
            for &n in order.iter().rev() {
                let i = *self.r.inst(n);
                let c = self.r.ctx(n);
                let next = self.r.rip(n) + i.len as u64;
                let mut out = 0;
                let to = |s: &mut Self, ctx: Option<u32>, rip: u64| match ctx
                    .and_then(|c| s.r.find(c, rip))
                {
                    Some(m) => s.live_in[m as usize],
                    None => s.exit_live(rip),
                };
                let guarded = matches!(i.op, Op::CallInd | Op::JmpInd)
                    || (i.op == Op::Ret && self.ret_guarded(n));
                match i.op {
                    Op::Jcc => {
                        out |= to(self, Some(c), i.target);
                        out |= to(self, Some(c), next);
                    }
                    Op::Jmp => out |= to(self, Some(c), i.target),
                    Op::Call => {
                        let cc = self.call_ctx(c, &i, next);
                        out |= to(self, cc, i.target);
                    }
                    Op::Ret => match self.ctx_ret(c) {
                        Some((up, ra)) => out |= to(self, Some(up), ra),
                        // (out of a function region's frame, Config::t2func_ret: what tier 1
                        // reads at the RET, as the exit there took)
                        None => out |= self.exit_live(self.r.rip(n)),
                    },
                    Op::CallInd | Op::JmpInd => out = ARITH,
                    _ => out |= to(self, Some(c), next),
                }
                let (rd, wr) = self.rw[n as usize];
                let at = if guarded {
                    self.exit_live(self.r.rip(n))
                } else {
                    0
                };
                let inn = (rd | (out & !wr) | at) & ARITH;
                if out != self.live_out[n as usize] || inn != self.live_in[n as usize] {
                    self.live_out[n as usize] = out;
                    self.live_in[n as usize] = inn;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The SSE runs: maximal chains of run instructions, each the only successor of the one
    /// before, which nothing else enters.
    fn runs(&mut self) {
        let order = self.r.order.clone();
        let mut inside = vec![false; self.r.p.nodes.len()];
        for &n in &order {
            if inside[n as usize] || !run_ok(self.r.inst(n)) {
                continue;
            }
            let mut chain = vec![n];
            loop {
                let m = *chain.last().unwrap();
                let i = self.r.inst(m);
                let next = self.r.rip(m) + i.len as u64;
                let Some(s) = self.r.find(self.r.ctx(m), next) else {
                    break;
                };
                if chain.len() >= MAX_RUN
                    || self.r.join(s)
                    || !run_ok(self.r.inst(s))
                    || inside[s as usize]
                {
                    break;
                }
                chain.push(s);
            }
            let (mut written, mut ren) = (0u32, 0u32);
            for &m in &chain {
                inside[m as usize] = true;
                self.run_member[m as usize] = true;
                let (rd, wr) = xmm_rw(self.r.inst(m));
                ren |= rd & !written;
                written |= wr;
            }
            self.run_start[n as usize] = Some(ren & written);
            self.run_last[*chain.last().unwrap() as usize] = true;
        }
    }

    // ---- code placement ----

    fn patch_to(&mut self, p: usize, to: usize) {
        let w = self.a.code[p / 4];
        if !reaches(w, p, to) {
            self.a.lost_reach = true;
            return;
        }
        self.a.code[p / 4] = retarget(w, p, to);
    }

    /// A branch word w to version v (placed now, or fixed up when it is).
    fn br_ver(&mut self, w: u32, v: u32) {
        let p = self.a.pos();
        self.a.e(w);
        match self.vers[v as usize].pos {
            Some(t) => self.patch_to(p, t),
            None => self.vers[v as usize].fix.push(p),
        }
    }

    /// A branch word w to the cold offset c.
    fn br_cold(&mut self, w: u32, c: usize) {
        let p = self.a.pos();
        self.a.e(w);
        self.to_cold.push((p, c));
    }

    /// B or BL to a tier-1 stub.
    fn b_abs(&mut self, bl: bool, abs: usize) {
        let p = self.a.pos() as u32;
        self.a.e(if bl { 0x9400_0000 } else { 0x1400_0000 });
        if self.in_cold {
            self.cold_relocs.push((p, bl, abs));
        } else {
            self.relocs.push((p, bl, abs));
        }
    }

    /// Emit cold code with f (the state is restored afterwards).
    fn cold<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Fail>) -> Result<T, Fail> {
        std::mem::swap(&mut self.a, &mut self.c);
        self.in_cold = true;
        let saved = self.st.clone();
        let r = f(self);
        self.st = saved;
        std::mem::swap(&mut self.a, &mut self.c);
        self.in_cold = false;
        r
    }

    /// RSP back in x15 (cold code: the state is not updated).
    fn rsp_norm(&mut self) {
        let d = self.st.delta;
        if self.env.bits32 {
            self.add32(RSP, RSP, d);
        } else {
            self.add_const(RSP, RSP, d);
        }
    }

    /// A cold exit to tier 1 at rip with the flags in live: the flags in tier 1's form, RSP,
    /// and a link slot. Returns its cold offset.
    fn exit_stub(&mut self, rip: u64, live: u64, kind: usize) -> Result<usize, Fail> {
        self.n_exits += 1;
        self.cold(|s| {
            let at = s.a.pos();
            let fl = s.st.fl;
            s.materialize(live)?;
            s.rsp_norm();
            s.count(if rip == s.head() { C_HEAD } else { kind });
            let carry = s.env.cfg.carrier_on() && live & ARITH != 0;
            if carry {
                s.carrier_exit(fl);
            }
            if rip == s.head() {
                // straight to the tier-1 head: blocks[head] is this region once installed, so
                // a link slot would come back here (a failed entry guard, or a NaN in an SSE run
                // at the head, would never end)
                s.b_abs(false, s.env.t1_head);
                return Ok(at);
            }
            let slot = s.a.pos();
            s.a.e(a64::b_word(slot, slot + 4));
            if carry {
                // (not linked yet: out to Rust, which reads the record)
                s.a.mrs_nzcv(FS2);
                s.a.movz(true, FOP, NZCV_OP as u32, 0);
            }
            s.a.mov_imm(true, X16, rip);
            if s.env.link {
                let d = slot as i64 - s.a.pos() as i64;
                s.a.adr(X17, d);
                s.a.orr_imm(true, X17, X17, EXIT_LINK);
            } else {
                s.a.movz(true, X17, 0, 0);
            }
            s.b_abs(false, s.env.exit);
            Ok(at)
        })
    }

    /// NZCV-CARRIER: the flags tier 1's form holds after [L::materialize] of state fl into the
    /// carrier, for an exit to tier 1 (FLAGS-CONTRACT.md §1): a record of a kind known here
    /// as tier 1 converts it ([translate::carrier_known]); fl Canon is the carrier's own record
    /// form (the entry save and a call's continuation write it), so NZCV from FS2; a state
    /// known by no kind goes by its kind at run time: the common kinds inline
    /// ([translate::carrier_dynamic]), else RFLAGS after the materialize helper for a record.
    /// Writes FRES, FS1, FS2, X16, X17 and NZCV (cold code).
    fn carrier_exit(&mut self, fl: Fs) {
        let known = match fl {
            Fs::Lazy(r) | Fs::IncDec(r, _) => Some((r.kind, r.size)),
            Fs::CfOnly(_) | Fs::Rot { .. } => Some((MATERIALIZED, 8)),
            // (under the carrier every live Canon is its record form: the region's entry and a
            // call's continuation save NZCV in FS2 with FOP = NZCV_OP, and nothing writes them
            // while the flags stay Canon)
            Fs::Canon => Some((NZCV, 8)),
            Fs::Dead => None,
        };
        if translate::carrier_known(&mut self.a, known, None) {
            return;
        }
        let done = if known.is_none() {
            let mut d = translate::carrier_dynamic(&mut self.a);
            if self.env.cfg.carrier_dyn_ext {
                let fall = self.a.cbz_fwd(false, false, X17);
                self.b_abs(true, self.env.carrier_dyn);
                // BL clobbered BASE (x30); restore it (MOVZ/MOVK leave NZCV, w17 and x11 intact)
                // so call_state's callers (call_out, call_out_ind) can still read BASE.
                self.a.mov_imm(true, BASE, self.head());
                d.push(self.a.cbz_fwd(false, true, X17));
                let here = self.a.pos();
                self.a.fix_bcond(fall, here);
            }
            d
        } else {
            Vec::new()
        };
        self.a.tst_imm(true, FOP, 0xff);
        let rf = self.a.bcond_fwd(Cond::Eq);
        self.helper_bl(HostSlot::Materialize);
        let here = self.a.pos();
        self.a.fix_bcond(rf, here);
        translate::carrier_from_rflags(&mut self.a);
        let here = self.a.pos();
        for p in done {
            self.a.fix_bcond(p, here);
        }
    }

    /// A deopt stub (design 10.1): the state st at guest instruction rip in tier 1's form (the
    /// flags in live, RSP), then out through the exit stub, never a link slot (the region may
    /// be dropped and its cache retired by then). Two entries: +0 for a guest fault (the fault
    /// handler set CpuState::fault_addr and fault_info: the run loop raises the page fault at
    /// rip), +8 for a write that dropped the region (fault.rs smc_fault: the instruction runs
    /// again alone in tier 1, SMC_STEP). The exit word is kept on the host stack across the
    /// state writes. Returns its cold offset.
    fn deopt_stub(&mut self, rip: u64, st: St, live: u64) -> Result<usize, Fail> {
        self.cold(|s| {
            s.st = st;
            let at = s.a.pos();
            s.a.movz(
                true,
                X16,
                (fault_code(Fault::PageFault) << 2 | EXIT_FAULT) as u32,
                0,
            );
            let b = s.a.pos();
            s.a.e(a64::b_word(b, at + 12));
            s.a.movz(true, X16, (SMC_STEP << 2 | EXIT_FAULT) as u32, 0);
            debug_assert_eq!(s.a.pos(), at + 12);
            s.a.stp_pre(X16, X16, a64::SP, -16);
            s.materialize(live)?;
            s.rsp_norm();
            s.a.ldr_post(X17, a64::SP, 16);
            s.a.mov_imm(true, X16, rip);
            s.b_abs(false, s.env.exit);
            Ok(at)
        })
    }

    /// The next main-code word is a guest memory access: its deopt record. Inside an SSE run it
    /// goes back to the run's first instruction; elsewhere to the start of this instruction,
    /// which must not have changed what that state reads (deopt_prefix).
    fn fault_point(&mut self) -> Result<(), Fail> {
        if self.in_cold {
            return Err(self.fail("guest access in cold code"));
        }
        let stub = match &self.run {
            Some(r) => r.deopt,
            None => {
                let live = self.live_in[self.cur as usize] & ARITH;
                let words = &self.a.code[self.ins_pos / 4..];
                if let Some(why) = deopt_prefix(words, &self.ins_st.fl, live != 0) {
                    return Err(self.fail(why));
                }
                match self.ins_stub {
                    Some(c) => c,
                    None => {
                        let (rip, st) = (self.rip(), self.ins_st.clone());
                        let c = self.deopt_stub(rip, st, live)?;
                        self.ins_stub = Some(c);
                        c
                    }
                }
            }
        };
        let p = self.a.pos();
        self.deopts.push((p, stub));
        Ok(())
    }

    /// One to the region's counter k (Env::counters; x16 and x17, which every place it is
    /// called from writes next: STADD, an LSE atomic, as on M1).
    fn count(&mut self, k: usize) {
        if self.env.counters == 0 {
            return;
        }
        self.a.mov_imm(true, X16, self.env.counters + 8 * k as u64);
        self.a.movz(true, X17, 1, 0);
        self.a.e(0xF820_001F | X17 << 16 | X16 << 5);
    }

    /// The safe-point check (tier 1's shape: ldrb w16, [x28, #PENDING]; cbnz w16): pending
    /// work leaves at rip with the state as it is.
    fn safe_point(&mut self, rip: u64, live: u64) -> Result<(), Fail> {
        self.a.ldr_uoff(1, X16, ST, off::PENDING);
        let p = self.a.cbz_fwd(false, true, X16);
        let c = self.cold(|s| {
            let at = s.a.pos();
            s.materialize(live)?;
            s.rsp_norm();
            s.count(C_SAFE);
            s.a.mov_imm(true, X16, rip);
            s.a.movz(true, X17, 0, 0);
            s.b_abs(false, s.env.exit);
            Ok(at)
        })?;
        self.to_cold.push((p, c));
        Ok(())
    }

    /// The version of node s for the state now (created if new).
    fn version(&mut self, s: u32) -> Result<u32, Fail> {
        let join = self.r.join(s);
        let live = self.live_in[s as usize];
        let mut st = self.st.clone();
        if live == 0 {
            st.fl = Fs::Dead;
        } else if live == fl::CF
            && let Some(cf) = self.carry_of(&st)
        {
            st.fl = Fs::CfOnly(cf);
        }
        if join {
            // (Config::t2_ret_fwd: the return addresses of the calls this node is inside stay
            // known; every edge into the version must bring them, checked below)
            if self.ret_join {
                let ras = &self.r.p.ctxs[self.r.ctx(s) as usize];
                st.slots
                    .retain(|x| matches!(x.2, Slot::Imm(a) if ras.contains(&a)));
            } else {
                st.slots.clear();
            }
            st.ad = None;
            st.nz = None;
            st.fp = None;
        }
        let key = Key {
            node: s,
            delta: st.delta,
            fl: st.fl,
            from: if join { NONE } else { self.cur_ver },
        };
        if let Some(&v) = self.keys.get(&key) {
            if self.ret_join
                && !self.vers[v as usize]
                    .st
                    .slots
                    .iter()
                    .all(|x| st.slots.contains(x))
            {
                return Err(Fail {
                    node: Some(s),
                    why: RET_JOIN,
                });
            }
            return Ok(v);
        }
        if self.nver[s as usize] >= MAX_VERSIONS {
            return Err(Fail {
                node: Some(s),
                why: "too many versions",
            });
        }
        let v = self.vers.len() as u32;
        self.vers.push(Ver {
            node: s,
            st,
            pos: None,
            fix: Vec::new(),
        });
        self.keys.insert(key, v);
        self.nver[s as usize] += 1;
        self.queue.push(v);
        Ok(v)
    }

    /// Go on at (ctx, rip): the version to place next, or a branch to it (or to an exit).
    fn to(&mut self, ctx: Option<u32>, rip: u64) -> Result<Option<u32>, Fail> {
        let s = ctx.and_then(|c| self.r.find(c, rip));
        let exit_done = std::mem::take(&mut self.exit_checked);
        // (Config::t2_poll: the plan's edges and the loop-exit checks it counts on, Self::poll_plan)
        debug_assert!(
            self.poll_edge_planned(s),
            "t2poll: edge {} -> {s:?} not in the plan",
            self.cur
        );
        debug_assert!(
            !self.env.cfg.t2_poll
                || exit_done
                || self.run.is_none()
                || self.run_member[self.cur as usize]
                || self.is_indirect(self.cur)
                || !self.r.leaves(self.cur, s),
            "t2poll: loop exit {} -> {s:?} counted as checked, none emitted",
            self.cur
        );
        if !exit_done && self.run.is_none() && self.r.leaves(self.cur, s) {
            self.loop_exit_check(rip, s)?;
        } else if !exit_done
            && !self.latch_done
            && let Some(s) = s
            && self.latch.contains(&(self.cur, s))
        {
            // (Config::t2_poll: a back edge's check, at its source's end)
            self.safe_point(rip, self.live_in[s as usize])?;
        }
        match s {
            Some(s) => {
                let v = self.version(s)?;
                if self.vers[v as usize].pos.is_some() {
                    self.br_ver(0x1400_0000, v);
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            None => {
                let live = self.exit_live(rip);
                let c = self.exit_stub(rip, live, C_BRANCH)?;
                self.br_cold(0x1400_0000, c);
                Ok(None)
            }
        }
    }

    /// A conditional branch word w to (ctx, rip).
    fn br_to(&mut self, w: u32, ctx: Option<u32>, rip: u64) -> Result<(), Fail> {
        let s = ctx.and_then(|c| self.r.find(c, rip));
        debug_assert!(
            self.poll_edge_planned(s),
            "t2poll: edge {} -> {s:?} not in the plan",
            self.cur
        );
        match s {
            Some(s) => {
                let v = self.version(s)?;
                self.br_ver(w, v);
            }
            None => {
                let live = self.exit_live(rip);
                let c = self.exit_stub(rip, live, C_BRANCH)?;
                self.br_cold(w, c);
            }
        }
        Ok(())
    }

    fn emit(&mut self, fp: bool) -> Result<(), Fail> {
        self.fp = fp;
        let head = self.head();
        // entry: the safe point first (Jit::link_entry skips it on forward links), the base
        // register, the MXCSR mode the region was specialized on
        // (NZCV-CARRIER: tier 1's edges and the enter stub hand over the flags in host NZCV;
        // the region reads tier 1's record form, so the carrier's record form after the safe
        // point, which a forward link skips)
        self.carried = self.env.cfg.carrier_on();
        self.safe_point(head, self.live_in[0])?;
        if std::mem::take(&mut self.carried) && self.live_in[0] & ARITH != 0 {
            self.a.mrs_nzcv(FS2);
            self.a.movz(true, FOP, NZCV_OP as u32, 0);
        }
        self.count(C_ENTRY);
        self.a.mov_imm(true, BASE, head);
        if fp {
            self.mxcsr_check(head, self.live_in[0], C_HEAD)?;
        }
        self.cur_ver = NONE;
        let v0 = self.version(0)?;
        let mut next = Some(v0);
        loop {
            let v = match next.take() {
                Some(v) => v,
                None => match self.queue.pop() {
                    Some(v) => v,
                    None => break,
                },
            };
            if self.vers[v as usize].pos.is_some() {
                continue;
            }
            next = self.place(v)?;
        }
        Ok(())
    }

    /// Leave for tier 1 at rip unless MXCSR's controls are the ones the region was specialized on.
    fn mxcsr_check(&mut self, rip: u64, live: u64, kind: usize) -> Result<(), Fail> {
        let want = self.r.p.mxcsr & 0xffc0;
        self.a.ldr_uoff(4, X16, ST, off::MXCSR);
        let ok = self.a.and_imm(false, X16, X16, 0xffc0);
        debug_assert!(ok);
        self.a.mov_imm(false, X17, want as u64);
        self.a.cmp(false, X16, X17);
        let c = self.exit_stub(rip, live, kind)?;
        self.br_cold(0x5400_0000 | Cond::Ne as u32, c);
        Ok(())
    }

    /// Place version v and lower its instruction; returns the version to place after it.
    fn place(&mut self, v: u32) -> Result<Option<u32>, Fail> {
        let here = self.a.pos();
        let fix = std::mem::take(&mut self.vers[v as usize].fix);
        self.vers[v as usize].pos = Some(here);
        for p in fix {
            self.patch_to(p, here);
        }
        let n = self.vers[v as usize].node;
        self.st = self.vers[v as usize].st.clone();
        self.cur = n;
        self.cur_ver = v;
        let rip = self.r.rip(n);
        self.bounds.push((here as u32, rip));
        self.latch_done = false;
        let check = match self.poll.get(n as usize) {
            Some(&p) => p == Poll::Header,
            None => self.r.header[n as usize],
        };
        if check {
            self.safe_point(rip, self.live_in[n as usize])?;
        }
        if let Some(ren) = self.run_start[n as usize] {
            // no carry in host C inside a run: its stubs (deopt, run_back) are made once, from
            // the state at its first instruction, and its align checks and screen set NZCV
            self.nz_clobber()?;
            let st = self.st.clone();
            let deopt = self.deopt_stub(rip, st, self.live_in[n as usize])?;
            self.run = Some(Run {
                start: n,
                ren,
                cur: std::array::from_fn(|x| XLoc {
                    full: x as V,
                    lane: None,
                }),
                next_t: VT0,
                pending: Vec::new(),
                acc: false,
                back: None,
                deopt,
            });
        }
        self.ins_pos = self.a.pos();
        self.ins_st = self.st.clone();
        self.ins_stub = None;
        let (_, wr) = self.rw[n as usize];
        self.keep = self.live_out[n as usize] & !wr & ARITH;
        self.lower()
    }

    // ---- values ----

    /// dst = r + v.
    fn add_const(&mut self, dst: R, r: R, v: i64) {
        if v == 0 {
            if dst != r {
                self.a.mov(true, dst, r);
            }
        } else if (1..4096).contains(&v) {
            self.a.add_imm(true, dst, r, v as u32);
        } else if (-4095..0).contains(&v) {
            self.a.sub_imm(true, dst, r, (-v) as u32);
        } else if (1..1 << 24).contains(&v) {
            // ADD (immediate, LSL #12), then the low 12 bits
            self.a.add_imm_lsl12(true, dst, r, (v >> 12) as u32);
            if v & 0xfff != 0 {
                self.a.add_imm(true, dst, dst, (v & 0xfff) as u32);
            }
        } else if (-(1 << 24) + 1..0).contains(&v) {
            let u = -v;
            self.a.sub_imm_lsl12(true, dst, r, (u >> 12) as u32);
            if u & 0xfff != 0 {
                self.a.sub_imm(true, dst, dst, (u & 0xfff) as u32);
            }
        } else {
            let t = if dst != r {
                dst
            } else if r != X17 {
                X17
            } else {
                X16
            };
            self.a.mov_imm(true, t, v as u64);
            self.a.add(true, dst, r, t);
        }
    }

    /// dst = r + v in 32-bit arithmetic (zero-extended; 32-bit code's registers and addresses).
    fn add32(&mut self, dst: R, r: R, v: i64) {
        let v = v as i32 as i64;
        if v == 0 {
            if dst != r {
                self.a.mov(false, dst, r);
            }
        } else if (1..4096).contains(&v) {
            self.a.add_imm(false, dst, r, v as u32);
        } else if (-4095..0).contains(&v) {
            self.a.sub_imm(false, dst, r, (-v) as u32);
        } else {
            let t = if dst != r {
                dst
            } else if r != X17 {
                X17
            } else {
                X16
            };
            self.a.mov_imm(false, t, v as u32 as u64);
            self.a.add(false, dst, r, t);
        }
    }

    /// rd = the guest address v (from BASE when near the head).
    fn guest_addr(&mut self, rd: R, v: u64) {
        let d = v.wrapping_sub(self.head()) as i64;
        if (-(1 << 24) + 1..1 << 24).contains(&d) {
            self.add_const(rd, BASE, d);
        } else {
            self.a.mov_imm(true, rd, v);
        }
    }

    /// rd = 0 iff r holds the guest address v (no NZCV change). rd may be r.
    fn guest_diff(&mut self, rd: R, r: R, v: u64) {
        let d = v.wrapping_sub(self.head()) as i64;
        if (-(1 << 24) + 1..1 << 24).contains(&d) {
            self.a.sub(true, rd, r, BASE);
            self.add_const(rd, rd, -d);
        } else {
            self.a.mov_imm(true, X17, v);
            self.a.sub(true, rd, r, X17);
        }
    }

    fn loc_into(&mut self, l: Loc, dst: R) -> Result<(), Fail> {
        let src = |s: &mut Self, x: Src, tmp: R| match x {
            Src::R(r) => r,
            Src::I(v) => {
                s.a.mov_imm(true, tmp, v as u64);
                tmp
            }
        };
        match l {
            Loc::Na => return Err(self.fail("flag operand not kept")),
            Loc::R(r) => {
                if r != dst {
                    self.a.mov(true, dst, r)
                }
            }
            Loc::I(v) => self.a.mov_imm(true, dst, v),
            Loc::Add(r, Src::I(v)) => self.add_const(dst, r, v),
            Loc::Sub(r, Src::I(v)) => self.add_const(dst, r, v.wrapping_neg()),
            Loc::Add(r, x) => {
                let b = src(self, x, dst);
                self.a.add(true, dst, r, b);
            }
            Loc::Sub(r, x) => {
                let b = src(self, x, dst);
                self.a.sub(true, dst, r, b);
            }
            Loc::And(r, Src::I(v)) => {
                if !self.a.and_imm(true, dst, r, v as u64) {
                    self.a.mov_imm(true, dst, v as u64);
                    self.a.and(true, dst, r, dst);
                }
            }
            Loc::And(r, x) => {
                let b = src(self, x, dst);
                self.a.and(true, dst, r, b);
            }
        }
        Ok(())
    }

    fn loc_reg(&mut self, l: Loc, tmp: R) -> Result<R, Fail> {
        match l {
            Loc::R(r) => Ok(r),
            _ => {
                self.loc_into(l, tmp)?;
                Ok(tmp)
            }
        }
    }

    // ---- flags ----

    fn free_lazy(&self, used: &[R]) -> Option<R> {
        LAZY.iter().copied().find(|l| !used.contains(l))
    }

    /// The flags become f; scratch registers it names are copied to free lazy-flag registers.
    fn set_fl(&mut self, mut f: Fs) -> Result<(), Fail> {
        loop {
            let used = fs_refs(&f);
            let Some(&r) = used.iter().find(|&&r| !stable(r)) else {
                break;
            };
            let l = self
                .free_lazy(&used)
                .ok_or(self.fail("no register for a flag operand"))?;
            self.a.mov(true, l, r);
            f = sub_fs(f, r, l);
        }
        self.st.fl = f;
        Ok(())
    }

    /// Before r is written: a live record naming it gets a copy.
    fn pre_write(&mut self, r: R) -> Result<(), Fail> {
        if self.keep == 0 {
            return Ok(());
        }
        let used = fs_refs(&self.st.fl);
        if !used.contains(&r) {
            return Ok(());
        }
        let l = self
            .free_lazy(&used)
            .ok_or(self.fail("no register to keep a flag operand"))?;
        self.a.mov(true, l, r);
        self.n_rescue += 1;
        self.st.fl = sub_fs(self.st.fl, r, l);
        if let Some((rec, cs)) = self.st.nz {
            self.st.nz = Some((sub_rec(rec, r, l), cs));
        }
        Ok(())
    }

    /// After r was written: what this region knew about its value goes.
    fn post_write(&mut self, r: R) {
        self.st.slots.retain(|s| s.2 != Slot::Reg(r));
        if let Some((b, i, _)) = self.st.ad {
            let br = if b == 4 { RSP } else { gp(b) };
            if br == r || gp(i) == r {
                self.st.ad = None;
            }
        }
        if r == RSP {
            self.st.slots.clear();
        }
        if r == RSP || r == gp(5) {
            self.st.fp = None;
        }
    }

    /// NZCV is about to change: a carry kept in host C moves to a register.
    fn nz_clobber(&mut self) -> Result<(), Fail> {
        if let Some(s) = host_cf(&self.st.fl) {
            let used = fs_refs(&self.st.fl);
            let l = self
                .free_lazy(&used)
                .ok_or(self.fail("no register for the carry"))?;
            self.a.cset(false, l, if s { Cond::Hs } else { Cond::Lo });
            self.n_rescue += 1;
            self.st.fl = match self.st.fl {
                Fs::IncDec(r, _) => Fs::IncDec(r, Cf::Reg(l)),
                _ => Fs::CfOnly(Cf::Reg(l)),
            };
        }
        self.st.nz = None;
        Ok(())
    }

    /// CF of state st as a Cf, when there is one.
    fn carry_of(&self, st: &St) -> Option<Cf> {
        match st.fl {
            Fs::Lazy(rec) => match rec.kind {
                LOGIC => Some(Cf::Zero),
                ADD | SUB | ADC | SBB => match st.nz {
                    Some((r2, Cs::Cf)) if r2 == rec => Some(Cf::Host(true)),
                    Some((r2, Cs::NotCf)) if r2 == rec => Some(Cf::Host(false)),
                    _ if rec.kind == ADD || rec.kind == SUB => Some(Cf::Rec(rec)),
                    _ => None,
                },
                _ => None,
            },
            Fs::IncDec(_, cf) | Fs::CfOnly(cf) => Some(cf),
            Fs::Rot { res, rol, size, .. } => {
                Some(Cf::Bit(res, if rol { 0 } else { size * 8 - 1 }))
            }
            Fs::Dead => Some(Cf::Zero),
            Fs::Canon => None,
        }
    }

    /// NZCV = the record's flags; what host C then holds.
    fn ensure_nz(&mut self, rec: Rec) -> Result<Cs, Fail> {
        if let Some((r2, cs)) = self.st.nz
            && r2 == rec
        {
            return Ok(cs);
        }
        self.nz_clobber()?;
        let sz = rec.size;
        let sf = sz == 8;
        let sh = 64 - 8 * sz as u32;
        let cs = match rec.kind {
            SUB | ADD => {
                let add = rec.kind == ADD;
                let a = self.loc_reg(rec.s1, X16)?;
                match rec.s2 {
                    Loc::I(v) if sz >= 4 && v < 4096 => {
                        if add {
                            self.a.adds_imm(sf, ZR, a, v as u32)
                        } else {
                            self.a.subs_imm(sf, ZR, a, v as u32)
                        }
                    }
                    s2 => {
                        let b = self.loc_reg(s2, X17)?;
                        if sz >= 4 {
                            if add {
                                self.a.cmn(sf, a, b)
                            } else {
                                self.a.cmp(sf, a, b)
                            }
                        } else {
                            // both operands at the top: N, Z, C, V of the 8/16-bit operation
                            self.a.lsl_imm(true, X16, a, sh);
                            let op = if add { 0xAB00_0000 } else { 0xEB00_0000 };
                            self.a.e(op | b << 16 | sh << 10 | X16 << 5 | ZR);
                        }
                    }
                }
                if add { Cs::Cf } else { Cs::NotCf }
            }
            LOGIC => {
                let r = self.loc_reg(rec.res, X16)?;
                if sz >= 4 {
                    self.a.ands(sf, ZR, r, r);
                } else {
                    self.a.lsl_imm(true, X16, r, sh);
                    self.a.ands(true, ZR, X16, X16);
                }
                Cs::Zero
            }
            INC | DEC if sz >= 4 => {
                let a = self.loc_reg(rec.s1, X16)?;
                if rec.kind == INC {
                    self.a.adds_imm(sf, ZR, a, 1);
                } else {
                    self.a.subs_imm(sf, ZR, a, 1);
                }
                Cs::Junk
            }
            ADC | SBB if matches!((rec.s1, rec.res), (Loc::R(_), Loc::R(_))) => {
                let adc = rec.kind == ADC;
                let (Loc::R(a), Loc::R(r)) = (rec.s1, rec.res) else {
                    unreachable!()
                };
                let b = self.loc_reg(rec.s2, X17)?;
                // the carry in, bit 0 of res - a - b (ADC) or a - b - res (SBB)
                if adc {
                    self.a.sub(sf, X16, r, a);
                    self.a.sub(sf, X16, X16, b);
                } else {
                    self.a.sub(sf, X16, a, b);
                    self.a.sub(sf, X16, X16, r);
                }
                self.a.and_imm(false, X16, X16, 1);
                // host C = the carry in for ADCS, its inverse for SBCS
                if adc {
                    self.a.subs_imm(false, ZR, X16, 1);
                } else {
                    self.a.cmp(false, ZR, X16);
                }
                if sz >= 4 {
                    if adc {
                        self.a.adcs(sf, ZR, a, b);
                    } else {
                        self.a.sbcs(sf, ZR, a, b);
                    }
                } else {
                    // at the top of a W register, the carry in as ones below b (a carry in
                    // of 1 then reaches the operation's bit 0 and leaves the low bits zero)
                    let sh = 32 - 8 * sz as u32;
                    self.a.sub(false, X16, ZR, X16);
                    self.a.and_imm(false, X16, X16, (1 << sh) - 1);
                    self.a.lsl_imm(false, X17, b, sh);
                    self.a.orr(false, X17, X17, X16);
                    self.a.lsl_imm(false, X16, a, sh);
                    if adc {
                        self.a.adcs(false, ZR, X16, X17);
                    } else {
                        self.a.sbcs(false, ZR, X16, X17);
                    }
                }
                if adc { Cs::Cf } else { Cs::NotCf }
            }
            _ => return Err(self.fail("flags of this producer")),
        };
        self.st.nz = Some((rec, cs));
        Ok(cs)
    }

    /// The AArch64 condition for x86 condition cc with NZCV set as cs says.
    fn map(&mut self, cc: u8, cs: Cs) -> Result<Cond, Fail> {
        let b = cc >> 1;
        let c = match (b, cs) {
            (5, _) => return Err(self.fail("parity")),
            (1 | 3, Cs::Junk) => return Err(self.fail("carry after INC/DEC")),
            (1, Cs::NotCf) => Cond::Lo,
            (1, Cs::Cf | Cs::Zero) => Cond::Hs,
            (3, Cs::Zero) => Cond::Eq,
            (3, Cs::NotCf) => Cond::Ls,
            (3, Cs::Cf) => {
                // CF | ZF needs C = !CF
                self.a.e(0xD500_401F);
                if let Some((rec, _)) = self.st.nz {
                    self.st.nz = Some((rec, Cs::NotCf));
                }
                Cond::Ls
            }
            (0, _) => Cond::Vs,
            (2, _) => Cond::Eq,
            (4, _) => Cond::Mi,
            (6, _) => Cond::Lt,
            _ => Cond::Le,
        };
        Ok(if cc & 1 != 0 { c.invert() } else { c })
    }

    /// How to test x86 condition cc now (z_ok: a register test may stand for it).
    fn test(&mut self, cc: u8, z_ok: bool) -> Result<Test, Fail> {
        let b = cc >> 1;
        let neg = cc & 1 != 0;
        let t = match self.st.fl {
            Fs::Lazy(rec) | Fs::IncDec(rec, _)
                if b == 2
                    && self.st.nz.map(|x| x.0) != Some(rec)
                    && rec.size >= 4
                    && matches!(rec.res, Loc::R(_)) =>
            {
                let Loc::R(r) = rec.res else { unreachable!() };
                Test::Z {
                    nz: neg,
                    sf: rec.size == 8,
                    r,
                }
            }
            Fs::Lazy(rec) => {
                let cs = self.ensure_nz(rec)?;
                Test::C(self.map(cc, cs)?)
            }
            Fs::IncDec(rec, cf) => {
                if b == 1 {
                    let v = self.cf_value(cf, X16)?;
                    Test::Z {
                        nz: !neg,
                        sf: true,
                        r: v,
                    }
                } else {
                    let cs = self.ensure_nz(rec)?;
                    Test::C(self.map(cc, cs)?)
                }
            }
            Fs::CfOnly(cf) if b == 1 => {
                let v = self.cf_value(cf, X16)?;
                Test::Z {
                    nz: !neg,
                    sf: true,
                    r: v,
                }
            }
            Fs::Rot { res, rol, size, .. } if b == 1 => {
                let v = self.cf_value(Cf::Bit(res, if rol { 0 } else { size * 8 - 1 }), X16)?;
                Test::Z {
                    nz: !neg,
                    sf: true,
                    r: v,
                }
            }
            Fs::Rot { base, .. } if b == 2 || b == 4 => {
                let cs = self.ensure_nz(base)?;
                Test::C(self.map(cc, cs)?)
            }
            _ => return Err(self.fail("flags this region cannot evaluate")),
        };
        match t {
            Test::Z { nz, sf, r } if !z_ok => {
                self.nz_clobber()?;
                self.a.cmp(sf, r, ZR);
                Ok(Test::C(if nz { Cond::Ne } else { Cond::Eq }))
            }
            t => Ok(t),
        }
    }

    /// CF as 0/1 in a register (dst unless it is somewhere already).
    fn cf_value(&mut self, cf: Cf, dst: R) -> Result<R, Fail> {
        match cf {
            Cf::Zero => Ok(ZR),
            Cf::Word => {
                self.a.ldr_uoff(8, dst, ST, off::RFLAGS);
                self.a.ubfx(true, dst, dst, 0, 1);
                Ok(dst)
            }
            Cf::Reg(r) => Ok(r),
            Cf::Bit(r, b) => {
                self.a.ubfx(true, dst, r, b as u32, 1);
                Ok(dst)
            }
            Cf::Host(s) => {
                self.a.cset(false, dst, if s { Cond::Hs } else { Cond::Lo });
                Ok(dst)
            }
            Cf::Rec(rec) => match rec.kind {
                LOGIC => Ok(ZR),
                ADD | SUB => {
                    // ADD: CF = res < src1; SUB: CF = src1 < src2 (unsigned, at the size)
                    let (x, y) = if rec.kind == ADD {
                        (rec.res, rec.s1)
                    } else {
                        (rec.s1, rec.s2)
                    };
                    let mut a = self.loc_reg(x, dst)?;
                    let mut b = self.loc_reg(y, X17)?;
                    if rec.size < 4 {
                        self.a.uxt(dst, a, rec.size);
                        self.a.uxt(X17, b, rec.size);
                        a = dst;
                        b = X17;
                    }
                    self.nz_clobber()?;
                    self.a.cmp(rec.size == 8, a, b);
                    self.a.cset(false, dst, Cond::Lo);
                    Ok(dst)
                }
                _ => Err(self.fail("carry of this producer")),
            },
        }
    }

    /// The region's entry flags' CF (tier 1's lazy form) into the RFLAGS word, as tier 1 does
    /// before an INC/DEC (the entry version of a loop head only). Config::flag_inline: tier
    /// 1's chain inline (translate.rs save_cf_body: INC/DEC and materialized records keep CF in
    /// RFLAGS, the common records and the shifts and ADC/SBB at the code's widths in a few
    /// words; PH1D: 325 k helper calls of SUB/4 a minute were this entry), the helper for the
    /// rest; without it the helper. The helper gets the guest address, which its profile key
    /// shows for a kind that is no record.
    fn entry_cf(&mut self) -> Result<Cf, Fail> {
        if self.st.fl != Fs::Canon {
            return Err(self.fail("carry from before the region"));
        }
        self.nz_clobber()?;
        self.st.ad = None;
        if !self.env.cfg.flag_inline {
            self.save_cf_helper();
            return Ok(Cf::Word);
        }
        self.a.and_imm(false, X16, FOP, 0xff);
        self.a
            .mov_imm(false, X17, 1 << MATERIALIZED | 1 << INC | 1 << DEC);
        self.a.lsrv(false, X17, X17, X16);
        let skip = self.a.tbz_fwd(true, X17, 0);
        let mut store = Vec::new();
        let sizes: &[u8] = if self.env.bits32 { &[4] } else { &[8, 4] };
        let rare = sizes
            .iter()
            .flat_map(|&s| [SHL, SHR, SAR, ADC, SBB].map(|k| (k, s)))
            .chain([(SBB, 1)]);
        let common = [
            (SUB, 4u8),
            (SUB, 8),
            (ADD, 4),
            (ADD, 8),
            (LOGIC, 4),
            (LOGIC, 8),
            (SUB, 1),
            (ADD, 1),
            (LOGIC, 1),
            (SUB, 2),
            (ADD, 2),
            (LOGIC, 2),
        ];
        if self.env.cfg.carrier_on() {
            // (NZCV-CARRIER: the entry save's record: CF = NOT C)
            self.a.cmp_imm(true, FOP, NZCV_OP as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            self.a.ubfx(true, X10, FS2, 29, 1);
            let ok = self.a.eor_imm(true, X10, X10, 1);
            debug_assert!(ok);
            store.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        for (kind, size) in common.into_iter().chain(rare) {
            self.a
                .cmp_imm(true, FOP, (kind | (size as u64) << 8) as u32);
            let next = self.a.bcond_fwd(Cond::Ne);
            let (x, y) = match kind {
                SUB => (FS1, FS2),
                ADD => (FRES, FS1),
                LOGIC => (ZR, ZR),
                _ => {
                    translate::cf_of_kind_words(&mut self.a, kind, size);
                    (X17, ZR)
                }
            };
            if kind == SUB || kind == ADD {
                // CF = x < y, unsigned at the size
                if size >= 4 {
                    self.a.cmp(size == 8, x, y);
                } else {
                    let sh = 64 - 8 * size as u32;
                    self.a.lsl_imm(true, X16, x, sh);
                    self.a.lsl_imm(true, X17, y, sh);
                    self.a.cmp(true, X16, X17);
                }
                self.a.cset(false, X10, Cond::Lo);
            } else {
                self.a.mov(true, X10, x);
            }
            store.push(self.a.bcond_fwd(Cond::Al));
            let here = self.a.pos();
            self.a.fix_bcond(next, here);
        }
        self.save_cf_helper();
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for p in store {
            self.a.fix_bcond(p, here);
        }
        self.rflags_bit(X10, 0);
        let to = self.a.pos();
        self.a.fix_tbz(skip, to);
        self.a.fix_bcond(done, to);
        Ok(Cf::Word)
    }

    /// helper_save_cf with the guest address (its profile key's site for a kind that is no
    /// record); the BL takes x30 (BASE, set again), and x12 (AD) is not saved by the stub. It
    /// keeps no x11 (only entry_cf calls it, never call_state, whose callers need x11: helper_bl).
    fn save_cf_helper(&mut self) {
        self.a.ldr_uoff(8, X9, TBL, HostSlot::SaveCf.off());
        self.a.mov_imm(true, X10, self.rip());
        self.b_abs(true, self.env.helper);
        self.a.mov_imm(true, BASE, self.head());
    }

    /// Host C = CF (ADC) or !CF (SBB) for a carry-reading instruction; false: CF is 0.
    fn carry_in(&mut self, adc: bool) -> Result<bool, Fail> {
        let cfinv = |s: &mut Self| s.a.e(0xD500_401F);
        match self.st.fl {
            Fs::Lazy(rec) => {
                let cs = self.ensure_nz(rec)?;
                match cs {
                    Cs::Zero => return Ok(false),
                    Cs::Junk => return Err(self.fail("carry after INC/DEC")),
                    Cs::Cf if !adc => cfinv(self),
                    Cs::NotCf if adc => cfinv(self),
                    _ => {}
                }
            }
            // NZCV-CARRIER: a pending ADD/SUB's carry is its compare again, host C its sense
            Fs::IncDec(_, Cf::Rec(rec)) | Fs::CfOnly(Cf::Rec(rec))
                if matches!(rec.kind, ADD | SUB) && self.env.cfg.carrier_on() =>
            {
                match self.ensure_nz(rec)? {
                    Cs::Cf if !adc => cfinv(self),
                    Cs::NotCf if adc => cfinv(self),
                    _ => {}
                }
            }
            Fs::IncDec(_, cf) | Fs::CfOnly(cf) => match cf {
                Cf::Zero => return Ok(false),
                Cf::Host(s) => {
                    if s != adc {
                        cfinv(self);
                    }
                }
                _ => {
                    let v = self.cf_value(cf, X16)?;
                    self.nz_clobber()?;
                    // C = (v >= 1) = CF
                    self.a.cmp_imm(true, v, 1);
                    if !adc {
                        cfinv(self);
                    }
                }
            },
            Fs::Rot { res, rol, size, .. } => {
                let v = self.cf_value(Cf::Bit(res, if rol { 0 } else { size * 8 - 1 }), X16)?;
                self.nz_clobber()?;
                self.a.cmp_imm(true, v, 1);
                if !adc {
                    cfinv(self);
                }
            }
            _ => return Err(self.fail("carry from before the region")),
        }
        self.st.nz = None;
        Ok(true)
    }

    /// RFLAGS word bit = v (0/1).
    fn rflags_bit(&mut self, v: R, bit: u32) {
        self.a.ldr_uoff(8, X17, ST, off::RFLAGS);
        self.a.bfi(true, X17, v, bit, 1);
        self.a.str_uoff(8, X17, ST, off::RFLAGS);
    }

    /// Tier 1's lazy registers = the record.
    fn lazy_write(&mut self, rec: Rec) -> Result<(), Fail> {
        let logic = rec.kind == LOGIC;
        self.loc_into(rec.res, X16)?;
        if !logic {
            self.loc_into(rec.s1, X17)?;
            self.loc_into(rec.s2, AD)?;
            self.st.ad = None;
        }
        if rec.size < 8 {
            self.a.uxt(X16, X16, rec.size);
            if !logic {
                self.a.uxt(X17, X17, rec.size);
                self.a.uxt(AD, AD, rec.size);
            }
        }
        self.a.mov(true, FRES, X16);
        if !logic {
            self.a.mov(true, FS1, X17);
            self.a.mov(true, FS2, AD);
        }
        self.a
            .movz(true, FOP, (rec.kind | (rec.size as u64) << 8) as u32, 0);
        Ok(())
    }

    /// Tier 1's form of the flags in live (an exit or a safe point; cold code).
    fn materialize(&mut self, live: u64) -> Result<(), Fail> {
        if self.carried && live & ARITH != 0 {
            self.a.mrs_nzcv(FS2);
            self.a.movz(true, FOP, NZCV_OP as u32, 0);
            return Ok(());
        }
        if live & ARITH == 0 {
            // (dead flags leave as MATERIALIZED unconditionally: tier 1 may enter a dead head
            // with a torn FOP, and set_fl may leave a guest value in FOP)
            self.a.movz(true, FOP, 0, 0);
            return Ok(());
        }
        match self.st.fl {
            Fs::Dead => Err(self.fail("live flags lost")),
            Fs::Canon => Ok(()),
            Fs::Lazy(rec) => self.lazy_write(rec),
            Fs::IncDec(rec, cf) => {
                if cf != Cf::Word {
                    let v = self.cf_value(cf, X16)?;
                    self.rflags_bit(v, 0);
                }
                self.lazy_write(rec)
            }
            Fs::CfOnly(cf) => {
                if cf != Cf::Word {
                    let v = self.cf_value(cf, X16)?;
                    self.rflags_bit(v, 0);
                }
                self.a.movz(true, FOP, 0, 0);
                Ok(())
            }
            Fs::Rot {
                base,
                res,
                rol,
                size,
            } => {
                if LAZY.contains(&res) {
                    return Err(self.fail("rotate result not in a guest register"));
                }
                // the others from base (the helper materializes them), then CF and OF
                self.lazy_write(base)?;
                self.helper_bl(HostSlot::Materialize);
                let top = size as u32 * 8 - 1;
                if rol {
                    self.a.ubfx(true, X16, res, 0, 1);
                } else {
                    self.a.ubfx(true, X16, res, top, 1);
                }
                self.rflags_bit(X16, 0);
                // OF: ROR, the top two bits XORed; ROL, the top bit XOR CF
                let sh = if rol { top } else { 1 };
                self.a
                    .e(0xCA00_0000 | res << 16 | sh << 10 | res << 5 | X16);
                self.a.ubfx(true, X16, X16, top, 1);
                self.rflags_bit(X16, 11);
                Ok(())
            }
        }
    }

    // ---- memory ----

    /// The base register and offset of a memory operand (RSP's offset folded in).
    fn addr(&mut self, m: &Mem) -> Result<(R, i64), Fail> {
        if self.env.bits32 && m.addr32 {
            return Ok(self.addr32(m));
        }
        if m.seg != Seg::None || m.addr32 {
            return Err(self.fail("segment or 32-bit address"));
        }
        let (hb, hi) = (m.base != NO_REG, m.index != NO_REG);
        let base = |b: u8| if b == 4 { RSP } else { gp(b) };
        let disp = if hb && m.base == 4 {
            m.disp + self.st.delta
        } else {
            m.disp
        };
        Ok(match (hb, hi) {
            (true, false) => (base(m.base), disp),
            (true, true) => {
                let key = (m.base, m.index, m.scale);
                if self.st.ad != Some(key) {
                    self.a
                        .add_lsl(true, AD, base(m.base), gp(m.index), m.scale as u32);
                    self.st.ad = Some(key);
                }
                (AD, disp)
            }
            (false, true) => {
                self.a.lsl_imm(true, X16, gp(m.index), m.scale as u32);
                (X16, disp)
            }
            (false, false) => {
                self.guest_addr(X16, disp as u64);
                (X16, 0)
            }
        })
    }

    /// [`Self::addr`] in 32-bit code (x86-t2-i386.md 2.1): the sum wraps at 4 GB as x86's does,
    /// so it is computed with 32-bit (zero-extending) arithmetic, as tier 1's `mem_addr32`, except
    /// in tier 1's two cases: a displacement in [-256, 0] off one register (only a base below 256,
    /// the null region, would wrap, to an address that faults as the guest's would), and ESP plus
    /// an offset in [-4096, 32767] (nothing is mapped below 64 KB, and a stack pointer is never
    /// within 32 KB of 4 GB). AD caches the wrapped base + (index << scale). With FS, the TEB's
    /// base is added to the wrapped offset (tier 1's `mem_addr`).
    fn addr32(&mut self, m: &Mem) -> (R, i64) {
        let d = m.disp as i32 as i64;
        let near = |o: i64| (-256..=0).contains(&o);
        let (r, off) = match (m.base != NO_REG, m.index != NO_REG) {
            (true, false) if m.base == 4 => {
                let o = self.st.delta + d;
                if (-4096..32768).contains(&o) {
                    (RSP, o)
                } else {
                    self.add32(X16, RSP, o);
                    (X16, 0)
                }
            }
            (true, false) if near(d) => (gp(m.base), d),
            (true, false) => {
                self.add32(X16, gp(m.base), d);
                (X16, 0)
            }
            (true, true) => {
                let key = (m.base, m.index, m.scale);
                if self.st.ad != Some(key) {
                    let b = if m.base == 4 { RSP } else { gp(m.base) };
                    self.a.add_lsl(false, AD, b, gp(m.index), m.scale as u32);
                    self.st.ad = Some(key);
                }
                let o = if m.base == 4 { self.st.delta + d } else { d };
                if near(o) {
                    (AD, o)
                } else {
                    self.add32(X16, AD, o);
                    (X16, 0)
                }
            }
            (false, true) => {
                self.a.lsl_imm(false, X16, gp(m.index), m.scale as u32);
                if near(d) {
                    (X16, d)
                } else {
                    self.add32(X16, X16, d);
                    (X16, 0)
                }
            }
            (false, false) => {
                self.guest_addr(X16, d as u32 as u64);
                (X16, 0)
            }
        };
        if m.seg != Seg::Fs {
            return (r, off);
        }
        self.add32(X16, r, off);
        self.a.ldr_uoff(8, X17, ST, off::FS_BASE);
        self.a.add(true, X16, X16, X17);
        (X16, 0)
    }

    /// LDR/STR (or the vector forms) at b + off, size bytes.
    fn access(
        &mut self,
        load: bool,
        vec: bool,
        size: u8,
        rt: R,
        b: R,
        off: i64,
    ) -> Result<(), Fail> {
        let sz = size as i64;
        let (b, off) = if off >= 0 && off % sz == 0 && off / sz < 4096 || (-256..256).contains(&off)
        {
            (b, off)
        } else {
            self.add_const(X17, b, off);
            (X17, 0)
        };
        let scaled = off >= 0 && off % sz == 0 && off / sz < 4096;
        self.fault_point()?;
        match (load, vec, scaled) {
            (true, false, true) => self.a.ldr_uoff(size, rt, b, off as u32),
            (true, false, false) => self.a.ldur(size, rt, b, off as i32),
            (false, false, true) => self.a.str_uoff(size, rt, b, off as u32),
            (false, false, false) => self.a.stur(size, rt, b, off as i32),
            (true, true, true) => self.a.vldr(size, rt, b, off as u32),
            (true, true, false) => self.a.vldur(size, rt, b, off as i32),
            (false, true, true) => self.a.vstr(size, rt, b, off as u32),
            (false, true, false) => self.a.vstur(size, rt, b, off as i32),
        }
        Ok(())
    }

    /// Offset from x15 of an RSP-based operand.
    /// The offset from x15 of a stack operand: ESP-based, or in 32-bit code EBP-based with EBP
    /// known as x15 + fp (`mov -4(%ebp), ...` in a frame; x86-t2-i386.md 2.4).
    fn stack_off(&self, m: &Mem) -> Option<i64> {
        if m.index != NO_REG || m.seg != Seg::None {
            return None;
        }
        match (m.base, self.st.fp) {
            (4, _) => Some(self.st.delta + m.disp),
            (5, Some(k)) if self.env.bits32 => Some(k + m.disp as i32 as i64),
            _ => None,
        }
    }

    /// Bytes of a stack word: 4 in 32-bit code.
    fn word(&self) -> u8 {
        if self.env.bits32 { 4 } else { 8 }
    }

    fn slot_put(&mut self, off: i64, size: u8, v: Option<Slot>) {
        self.st
            .slots
            .retain(|s| !(s.0 < off + size as i64 && off < s.0 + s.1 as i64));
        if let Some(v) = v {
            self.st.slots.push((off, size, v));
        }
    }

    /// rt = the size-byte value at m (zero-extended), forwarded from a stack slot this region
    /// stored when it can be.
    fn load(&mut self, size: u8, rt: R, m: &Mem) -> Result<(), Fail> {
        if let Some(o) = self.stack_off(m)
            && let Some(&(_, _, v)) = self.st.slots.iter().find(|s| s.0 == o && s.1 == size)
        {
            match v {
                Slot::Imm(c) => self.a.mov_imm(true, rt, c),
                Slot::Reg(r) => {
                    if size < 4 {
                        self.a.uxt(rt, r, size)
                    } else if size == 4 {
                        self.a.mov(false, rt, r)
                    } else if r != rt {
                        self.a.mov(true, rt, r)
                    }
                }
            }
            self.n_fwd += 1;
            return Ok(());
        }
        self.mem_access(true, false, size, rt, m)
    }

    /// The size-byte value in v to m; known says what it is for the stack slot record.
    fn store(&mut self, size: u8, v: R, m: &Mem, known: Option<Slot>) -> Result<(), Fail> {
        self.mem_access(false, false, size, v, m)?;
        self.stored(m, size, known);
        Ok(())
    }

    /// rt to or from m: one register-offset access for base + index (scaled by 1 or by the
    /// size) with no displacement when that address is not the cached one, else through addr.
    fn mem_access(&mut self, load: bool, vec: bool, size: u8, rt: R, m: &Mem) -> Result<(), Fail> {
        if m.seg == Seg::None
            && !m.addr32
            && m.base != NO_REG
            && m.base != 4
            && m.index != NO_REG
            && m.disp == 0
            && (m.scale == 0 || 1u32 << m.scale == size as u32)
            && self.st.ad != Some((m.base, m.index, m.scale))
        {
            let (b, x, sh) = (gp(m.base), gp(m.index), m.scale != 0);
            self.fault_point()?;
            match (load, vec) {
                (true, false) => self.a.ldr_reg(size, rt, b, x, sh),
                (false, false) => self.a.str_reg(size, rt, b, x, sh),
                (true, true) => self.a.vldr_reg(size, rt, b, x, sh),
                (false, true) => self.a.vstr_reg(size, rt, b, x, sh),
            }
            return Ok(());
        }
        let (b, o) = self.addr(m)?;
        self.access(load, vec, size, rt, b, o)
    }

    fn stored(&mut self, m: &Mem, size: u8, known: Option<Slot>) {
        match self.stack_off(m) {
            Some(o) => self.slot_put(o, size, if size >= 4 { known } else { None }),
            // a store anywhere else may have written any stack slot
            None => self.st.slots.clear(),
        }
    }

    fn vload(&mut self, size: u8, v: V, m: &Mem) -> Result<(), Fail> {
        self.mem_access(true, true, size, v, m)
    }

    /// The register value of guest RSP (x15 + delta) in tmp, or x15.
    fn rsp_val(&mut self, tmp: R) -> R {
        if self.st.delta == 0 {
            return RSP;
        }
        let d = self.st.delta;
        if self.env.bits32 {
            self.add32(tmp, RSP, d);
        } else {
            self.add_const(tmp, RSP, d);
        }
        tmp
    }

    /// A source operand of size bytes (memory loaded into tmp).
    fn src(&mut self, o: &Operand, size: u8, tmp: R) -> Result<Src, Fail> {
        Ok(match *o {
            Operand::Imm(v) => Src::I(v),
            Operand::Gpr { num: 4, .. } => Src::R(self.rsp_val(tmp)),
            Operand::Gpr { num, .. } => Src::R(gp(num)),
            Operand::Mem(m) => {
                self.load(size, tmp, &m)?;
                Src::R(tmp)
            }
            _ => return Err(self.fail("operand")),
        })
    }

    /// A register holding s (an immediate goes to tmp, zero to XZR).
    fn src_reg(&mut self, s: Src, size: u8, tmp: R) -> R {
        match s {
            Src::R(r) => r,
            Src::I(v) => {
                let v = v as u64 & mask(size.max(4));
                if v == 0 {
                    return ZR;
                }
                self.a.mov_imm(size == 8, tmp, v);
                tmp
            }
        }
    }

    /// Write the size-byte value v to guest register num (x86's partial-register rules).
    fn set_gpr(&mut self, num: u8, size: u8, v: R) -> Result<(), Fail> {
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        let h = gp(num);
        self.pre_write(h)?;
        match size {
            8 => {
                if v != h {
                    self.a.mov(true, h, v)
                }
            }
            4 => self.a.mov(false, h, v),
            s => self.a.bfi(true, h, v, 0, 8 * s as u32),
        }
        self.post_write(h);
        Ok(())
    }

    // ---- instructions ----

    /// Lower the current node; returns the version to place next.
    fn lower(&mut self) -> Result<Option<u32>, Fail> {
        let i = *self.inst();
        let ctx = Some(self.r.ctx(self.cur));
        let next = self.next_rip();
        if self.run.is_some() {
            self.sse_run(&i)?;
            if self.run_last[self.cur as usize] {
                self.close_run()?;
            }
            return self.to(ctx, next);
        }
        match i.op {
            Op::Jcc => return self.jcc(&i),
            Op::Jmp => return self.to(ctx, i.target),
            Op::Call => return self.call(&i),
            Op::CallInd | Op::JmpInd => return self.indirect(&i),
            Op::Ret => return self.ret(&i),
            Op::Nop | Op::Fwait => {}
            Op::Mov => self.mov(&i)?,
            Op::Movzx | Op::Movsx | Op::Movsxd => self.extend(&i)?,
            Op::Lea => self.lea(&i)?,
            Op::Add
            | Op::Or
            | Op::Adc
            | Op::Sbb
            | Op::And
            | Op::Sub
            | Op::Xor
            | Op::Cmp
            | Op::Test => self.alu(&i)?,
            Op::Inc | Op::Dec => self.incdec(&i)?,
            Op::Not => {
                let Operand::Gpr {
                    num,
                    size: s @ (4 | 8),
                } = i.ops[0]
                else {
                    return Err(self.fail("NOT operand"));
                };
                let h = gp(num);
                self.pre_write(h)?;
                self.a.orn(s == 8, h, ZR, h);
                self.post_write(h);
            }
            Op::Imul => self.imul(&i)?,
            Op::Shl | Op::Shr | Op::Sar | Op::Rol | Op::Ror => self.shift(&i)?,
            Op::Push => self.push(&i)?,
            Op::Pop => self.pop(&i)?,
            Op::Leave => self.leave(&i)?,
            Op::Setcc => self.setcc(&i)?,
            Op::Cmov => self.cmov(&i)?,
            Op::MovX { .. } | Op::Movss if matches!(i.ops[0], Operand::Mem(_)) => {
                // a store (an SSE run never holds one)
                let (Operand::Mem(m), Operand::Xmm(x)) = (i.ops[0], i.ops[1]) else {
                    return Err(self.fail("SSE store"));
                };
                let size = if i.op == Op::Movss { 4 } else { 16 };
                let (b, o) = self.addr(&m)?;
                let (b, o) = if matches!(i.op, Op::MovX { aligned: true }) {
                    self.align_at(b, o, None)?
                } else {
                    (b, o)
                };
                self.access(false, true, size, x as V, b, o)?;
                self.stored(&m, size, None);
            }
            _ => return Err(self.fail("not lowered")),
        }
        self.to(ctx, next)
    }

    /// Fault on a misaligned 16-byte operand at r: tier 1 redoes the instruction (or the SSE
    /// run, from its start).
    /// An aligned 16-byte access at b + off: its alignment check, then the base and offset the
    /// access takes (b + off in X17; Config::shuf_single: an offset that is a multiple of 16
    /// leaves the alignment the base's, and stays in the access).
    fn align_at(&mut self, b: R, off: i64, run_start: Option<u32>) -> Result<(R, i64), Fail> {
        if self.env.cfg.shuf_single && off % 16 == 0 {
            self.align_exit(b, run_start)?;
            return Ok((b, off));
        }
        self.add_const(X17, b, off);
        self.align_exit(X17, run_start)?;
        Ok((X17, 0))
    }

    fn align_exit(&mut self, r: R, run_start: Option<u32>) -> Result<(), Fail> {
        self.nz_clobber()?;
        let ok = self.a.tst_imm(true, r, 15);
        debug_assert!(ok);
        let c = match run_start {
            Some(s) => self.run_back(s)?,
            None => {
                let live = self.live_in[self.cur as usize];
                let rip = self.rip();
                self.exit_stub(rip, live, C_ALIGN)?
            }
        };
        self.br_cold(0x5400_0000 | Cond::Ne as u32, c);
        Ok(())
    }

    fn mov(&mut self, i: &Inst) -> Result<(), Fail> {
        let s = i.size;
        match (i.ops[0], i.ops[1]) {
            (Operand::Gpr { num: 4, size: 8 }, Operand::Gpr { num, size: 8 }) => {
                // RSP = a register: the offset is gone (`mov rsp, rsp` keeps its value)
                self.pre_write(RSP)?;
                let v = if num == 4 { self.rsp_val(X9) } else { gp(num) };
                self.a.mov(true, RSP, v);
                self.st.delta = 0;
                self.post_write(RSP);
            }
            (Operand::Gpr { num: 4, size: 4 }, Operand::Gpr { num, size: 4 })
                if self.env.bits32 =>
            {
                // ESP = a register (x86-t2-i386.md 2.4): `mov esp, ebp` with EBP known as
                // x15 + fp moves only the offset, and the stored slots stay known
                match (num, self.st.fp) {
                    (4, _) => {}
                    (5, Some(k)) => self.st.delta = k,
                    _ => {
                        self.pre_write(RSP)?;
                        self.a.mov(false, RSP, gp(num));
                        self.st.delta = 0;
                        self.post_write(RSP);
                    }
                }
            }
            (Operand::Gpr { num: 5, size: 4 }, Operand::Gpr { num: 4, size: 4 })
                if self.env.bits32 =>
            {
                // `mov ebp, esp`: EBP = x15 + delta from here on, until EBP or x15 is written
                let v = self.rsp_val(X9);
                self.set_gpr(5, 4, v)?;
                self.st.fp = Some(self.st.delta);
            }
            (Operand::Gpr { num, .. }, Operand::Imm(v)) => {
                if s >= 4 {
                    let h = gp(num);
                    if num == 4 {
                        return Err(self.fail("RSP written"));
                    }
                    self.pre_write(h)?;
                    self.a.mov_imm(s == 8, h, v as u64 & mask(s));
                    self.post_write(h);
                } else {
                    self.a.mov_imm(false, X9, v as u64 & mask(s));
                    self.set_gpr(num, s, X9)?;
                }
            }
            (Operand::Gpr { num, .. }, Operand::Gpr { .. }) => {
                let v = self.src(&i.ops[1], s, X9)?;
                let Src::R(v) = v else { unreachable!() };
                self.set_gpr(num, s, v)?;
            }
            (Operand::Gpr { num, .. }, Operand::Mem(m)) => {
                if s >= 4 && num != 4 {
                    let h = gp(num);
                    self.pre_write(h)?;
                    self.load(s, h, &m)?;
                    self.post_write(h);
                } else {
                    self.load(s, X9, &m)?;
                    self.set_gpr(num, s, X9)?;
                }
            }
            (Operand::Mem(m), src @ (Operand::Gpr { .. } | Operand::Imm(_))) => {
                let v = self.src(&src, s, X9)?;
                let known = match v {
                    Src::I(c) => Some(Slot::Imm(c as u64 & mask(s))),
                    Src::R(r) if stable(r) && r != RSP => Some(Slot::Reg(r)),
                    _ => None,
                };
                let r = self.src_reg(v, s, X9);
                self.store(s, r, &m, known)?;
            }
            _ => return Err(self.fail("MOV form")),
        }
        Ok(())
    }

    fn extend(&mut self, i: &Inst) -> Result<(), Fail> {
        let s = i.size;
        let Operand::Gpr { num, .. } = i.ops[0] else {
            return Err(self.fail("extend destination"));
        };
        let sx = i.op != Op::Movzx;
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        // a zero-extending load straight into a 32/64-bit destination
        if let (false, Operand::Mem(m), 4 | 8) = (sx, i.ops[1], s) {
            let h = gp(num);
            self.pre_write(h)?;
            self.load(m.size, h, &m)?;
            self.post_write(h);
            return Ok(());
        }
        let (r, from) = match i.ops[1] {
            Operand::Gpr { num: 4, .. } => return Err(self.fail("extend of RSP")),
            Operand::Gpr { num: n, size: f } => (gp(n), f),
            Operand::Mem(m) => {
                self.load(m.size, X9, &m)?;
                (X9, m.size)
            }
            _ => return Err(self.fail("extend source")),
        };
        let (dst, sz) = if s >= 4 { (gp(num), s) } else { (X9, 4) };
        if s >= 4 {
            self.pre_write(dst)?;
        }
        let top = 8 * from as u32 - 1;
        if sx {
            self.a.sbfm(sz == 8, dst, r, 0, top);
        } else {
            self.a.ubfm(false, dst, r, 0, top);
        }
        if s >= 4 {
            self.post_write(dst);
            Ok(())
        } else {
            self.set_gpr(num, s, X9)
        }
    }

    fn lea(&mut self, i: &Inst) -> Result<(), Fail> {
        let (Operand::Gpr { num, size: s }, Operand::Mem(m)) = (i.ops[0], i.ops[1]) else {
            return Err(self.fail("LEA form"));
        };
        // (a 32-bit LEA's result is the low half of the sum, with or without a 32-bit address)
        if (m.addr32 && !(self.env.bits32 && s == 4)) || s < 4 {
            return Err(self.fail("LEA size"));
        }
        if num == 4 {
            // lea n(%rsp), %rsp
            if m.base == 4 && m.index == NO_REG && (s == 8 || self.env.bits32) {
                self.st.delta += m.disp;
                return Ok(());
            }
            if self.env.bits32 && m.base != NO_REG && m.index == NO_REG {
                // `lea esp, [ebp - n]`: the offset from a known EBP, else ESP written
                if let (5, Some(k)) = (m.base, self.st.fp) {
                    self.st.delta = k + m.disp;
                    return Ok(());
                }
                self.pre_write(RSP)?;
                self.add32(RSP, gp(m.base), m.disp);
                self.st.delta = 0;
                self.post_write(RSP);
                return Ok(());
            }
            return Err(self.fail("RSP written"));
        }
        let h = gp(num);
        let sf = s == 8;
        let base = |b: u8| if b == 4 { RSP } else { gp(b) };
        let disp = if m.base == 4 {
            m.disp + self.st.delta
        } else {
            m.disp
        };
        self.pre_write(h)?;
        let from = match (m.base != NO_REG, m.index != NO_REG) {
            (true, true) => {
                self.a
                    .add_lsl(sf, h, base(m.base), gp(m.index), m.scale as u32);
                h
            }
            (true, false) => base(m.base),
            (false, true) => {
                self.a.lsl_imm(sf, h, gp(m.index), m.scale as u32);
                h
            }
            (false, false) => {
                self.guest_addr(h, disp as u64);
                if !sf {
                    self.a.mov(false, h, h);
                }
                self.post_write(h);
                return Ok(());
            }
        };
        if !sf && (-4095..4096).contains(&disp) {
            // 32-bit arithmetic: the result zero-extended as x86's
            if disp > 0 {
                self.a.add_imm(false, h, from, disp as u32);
            } else if disp < 0 {
                self.a.sub_imm(false, h, from, (-disp) as u32);
            } else if from != h {
                self.a.mov(false, h, from);
            }
        } else {
            self.add_const(h, from, disp);
            if !sf {
                self.a.mov(false, h, h);
            }
        }
        self.post_write(h);
        Ok(())
    }

    fn alu(&mut self, i: &Inst) -> Result<(), Fail> {
        let s = i.size;
        let sf = s == 8;
        let (d, so) = (i.ops[0], i.ops[1]);
        let live = self.live_out[self.cur as usize] & ARITH != 0;
        let node = self.cur;
        if let Operand::Gpr { num: 4, .. } = d {
            // RSP arithmetic by a constant folds into the offset
            if let (Operand::Imm(v), Op::Add | Op::Sub) = (so, i.op)
                && (s == 8 || (s == 4 && self.env.bits32))
                && !live
            {
                self.st.delta += if i.op == Op::Add { v } else { -v };
                return Ok(());
            }
            // 32-bit code keeps every flag live across a RET, so a cdecl caller's `add esp, n`
            // after a call often has live flags: the offset still folds, and the flags are a
            // record of the sum (x15 plus the offsets), written only where something reads them
            if let (Operand::Imm(v), Op::Add | Op::Sub, 4) = (so, i.op, s)
                && self.env.bits32
            {
                let add = i.op == Op::Add;
                let at = |d: i64| match d {
                    0 => Loc::R(RSP),
                    d => Loc::Add(RSP, Src::I(d)),
                };
                let s1 = at(self.st.delta);
                self.st.delta += if add { v } else { -v };
                self.set_fl(Fs::Lazy(Rec {
                    node,
                    kind: if add { ADD } else { SUB },
                    size: 4,
                    res: at(self.st.delta),
                    s1,
                    s2: Loc::I(v as u64 & mask(4)),
                }))?;
                self.st.nz = None;
                return Ok(());
            }
            if !matches!(i.op, Op::Cmp | Op::Test) {
                return Err(self.fail("RSP arithmetic"));
            }
        }
        // xor r, r / sub r, r: zero
        if matches!(i.op, Op::Xor | Op::Sub)
            && d == so
            && let Operand::Gpr { num, size: 4 | 8 } = d
        {
            let h = gp(num);
            self.pre_write(h)?;
            self.a.movz(false, h, 0, 0);
            self.post_write(h);
            if live {
                let kind = if i.op == Op::Xor { LOGIC } else { SUB };
                self.set_fl(Fs::Lazy(Rec {
                    node,
                    kind,
                    size: s,
                    res: Loc::I(0),
                    s1: Loc::R(h),
                    s2: Loc::R(h),
                }))?;
                self.st.nz = None;
            }
            return Ok(());
        }
        let carry = match i.op {
            Op::Adc | Op::Sbb => self.carry_in(i.op == Op::Adc)?,
            _ => false,
        };
        let a = match d {
            Operand::Gpr { num: 4, .. } => self.rsp_val(X9),
            Operand::Gpr { num, .. } => gp(num),
            Operand::Mem(m) => {
                self.load(s, X9, &m)?;
                X9
            }
            _ => return Err(self.fail("ALU destination")),
        };
        let mut b = self.src(&so, s, X10)?;
        let writes = !matches!(i.op, Op::Cmp | Op::Test);
        let home = matches!(d, Operand::Gpr { size: 4 | 8, .. });
        let rd = if home { a } else { X11 };
        // the register the result lands in: an 8/16-bit destination register is merged into
        // its home (set_gpr), which the source may be too (`add al,al`)
        let written = match d {
            Operand::Gpr { num, size: 1 | 2 } => gp(num),
            _ => rd,
        };
        if live && writes && b == Src::R(written) {
            // the source is overwritten: the record keeps a copy
            self.a.mov(true, X10, written);
            b = Src::R(X10);
        }
        let imm12 = |v: i64| (0..4096).contains(&v) || (-4095..0).contains(&v);
        if writes && home {
            self.pre_write(rd)?;
        }
        // an ADC/SBB whose flags live on keeps its first operand for the record (an exit or safe
        // point writes tier 1's ADC/SBB record, whose CF and AF need it; with the NZCV carrier
        // and without it)
        let kept = if carry && live && writes && matches!(d, Operand::Gpr { .. }) && stable(a) {
            let l = self.free_lazy(&fs_refs(&self.st.fl));
            if let Some(l) = l {
                self.a.mov(true, l, a);
            }
            l
        } else {
            None
        };
        let mut nzcv = None;
        match i.op {
            Op::Add | Op::Sub => {
                let sub = i.op == Op::Sub;
                let fs = live && s >= 4;
                match b {
                    Src::I(v) if imm12(v) => {
                        let (neg, m) = if v < 0 {
                            (!sub, (-v) as u32)
                        } else {
                            (sub, v as u32)
                        };
                        match (neg, fs) {
                            (false, false) => self.a.add_imm(sf, rd, a, m),
                            (true, false) => self.a.sub_imm(sf, rd, a, m),
                            (false, true) => self.a.adds_imm(sf, rd, a, m),
                            (true, true) => self.a.subs_imm(sf, rd, a, m),
                        }
                        // (an ADD of -m as SUBS m: C = a >= m, x86's carry of a + (2^n - m)
                        // too; C keeps the x86 operation's sense either way)
                        if fs {
                            nzcv = Some(if sub { Cs::NotCf } else { Cs::Cf });
                        }
                    }
                    _ => {
                        let r = self.src_reg(b, s, X10);
                        match (sub, fs) {
                            (false, false) => self.a.add(sf, rd, a, r),
                            (true, false) => self.a.sub(sf, rd, a, r),
                            (false, true) => self.a.adds(sf, rd, a, r),
                            (true, true) => self.a.subs(sf, rd, a, r),
                        }
                        if fs {
                            nzcv = Some(if sub { Cs::NotCf } else { Cs::Cf });
                        }
                    }
                }
            }
            Op::And | Op::Or | Op::Xor => {
                let fs = live && s >= 4 && i.op == Op::And;
                let done = match b {
                    Src::I(v) => {
                        let v = v as u64 & mask(s.max(4));
                        match (i.op, fs) {
                            (Op::And, true) => self.a.ands_imm(sf, rd, a, v),
                            (Op::And, false) => self.a.and_imm(sf, rd, a, v),
                            (Op::Or, _) => self.a.orr_imm(sf, rd, a, v),
                            _ => self.a.eor_imm(sf, rd, a, v),
                        }
                    }
                    Src::R(_) => false,
                };
                if !done {
                    let r = self.src_reg(b, s, X10);
                    match (i.op, fs) {
                        (Op::And, true) => self.a.ands(sf, rd, a, r),
                        (Op::And, false) => self.a.and(sf, rd, a, r),
                        (Op::Or, _) => self.a.orr(sf, rd, a, r),
                        _ => self.a.eor(sf, rd, a, r),
                    }
                }
                if fs {
                    nzcv = Some(Cs::Zero);
                }
            }
            Op::Adc | Op::Sbb => {
                let adc = i.op == Op::Adc;
                let r = self.src_reg(b, s, X10);
                let fs = live && s >= 4;
                // (CF known to be 0: a plain ADD or SUB)
                match (carry, adc, fs) {
                    (false, true, false) => self.a.add(sf, rd, a, r),
                    (false, false, false) => self.a.sub(sf, rd, a, r),
                    (false, true, true) => self.a.adds(sf, rd, a, r),
                    (false, false, true) => self.a.subs(sf, rd, a, r),
                    (true, true, false) => self.a.adc(sf, rd, a, r),
                    (true, false, false) => self.a.sbc(sf, rd, a, r),
                    // ADCS / SBCS
                    (true, true, true) => self
                        .a
                        .e((if sf { 0xBA00_0000 } else { 0x3A00_0000 }) | r << 16 | a << 5 | rd),
                    (true, false, true) => self
                        .a
                        .e((if sf { 0xFA00_0000 } else { 0x7A00_0000 }) | r << 16 | a << 5 | rd),
                }
                if fs {
                    nzcv = Some(if adc { Cs::Cf } else { Cs::NotCf });
                }
            }
            _ => {}
        }
        if writes {
            if home {
                self.post_write(rd);
            } else {
                match d {
                    Operand::Gpr { num, .. } => self.set_gpr(num, s, X11)?,
                    Operand::Mem(m) => self.store(s, X11, &m, None)?,
                    _ => {}
                }
            }
        }
        if !live {
            self.st.fl = Fs::Dead;
            self.st.nz = None;
            return Ok(());
        }
        let res_reg = match d {
            Operand::Gpr { num, size: 1 | 2 } => gp(num),
            _ => rd,
        };
        let bl = match b {
            Src::R(r) => Loc::R(r),
            Src::I(v) => Loc::I(v as u64 & mask(s)),
        };
        let rec = |kind, res, s1, s2| Rec {
            node,
            kind,
            size: s,
            res,
            s1,
            s2,
        };
        let r = match i.op {
            Op::Add => rec(ADD, Loc::R(res_reg), Loc::Sub(res_reg, b), bl),
            Op::Sub => rec(SUB, Loc::R(res_reg), Loc::Add(res_reg, b), bl),
            Op::And | Op::Or | Op::Xor => rec(LOGIC, Loc::R(res_reg), Loc::Na, Loc::Na),
            Op::Test => rec(LOGIC, Loc::And(a, b), Loc::R(a), bl),
            Op::Cmp => rec(SUB, Loc::Sub(a, b), Loc::R(a), bl),
            Op::Adc if !carry => rec(ADD, Loc::R(res_reg), Loc::Sub(res_reg, b), bl),
            Op::Sbb if !carry => rec(SUB, Loc::R(res_reg), Loc::Add(res_reg, b), bl),
            Op::Adc => rec(ADC, Loc::R(res_reg), kept.map_or(Loc::Na, Loc::R), bl),
            _ => rec(SBB, Loc::R(res_reg), kept.map_or(Loc::Na, Loc::R), bl),
        };
        self.set_fl(Fs::Lazy(r))?;
        self.st.nz = match (self.st.fl, nzcv) {
            (Fs::Lazy(r), Some(cs)) => Some((r, cs)),
            _ => None,
        };
        Ok(())
    }

    fn incdec(&mut self, i: &Inst) -> Result<(), Fail> {
        let Operand::Gpr {
            num,
            size: s @ (4 | 8),
        } = i.ops[0]
        else {
            return Err(self.fail("INC/DEC operand"));
        };
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        let h = gp(num);
        let sf = s == 8;
        let dec = i.op == Op::Dec;
        let lo = self.live_out[self.cur as usize] & ARITH;
        // what this instruction keeps (CF), then its operand's copy if CF names it
        let cf = if lo & fl::CF != 0 {
            match self.carry_of(&self.st.clone()) {
                Some(cf) => cf,
                None => self.entry_cf()?,
            }
        } else {
            Cf::Zero
        };
        self.st.fl = Fs::CfOnly(cf);
        self.pre_write(h)?;
        let Fs::CfOnly(cf) = self.st.fl else {
            unreachable!()
        };
        let others = lo & !fl::CF != 0;
        let fs = others && !matches!(cf, Cf::Host(_));
        match (dec, fs) {
            (false, false) => self.a.add_imm(sf, h, h, 1),
            (true, false) => self.a.sub_imm(sf, h, h, 1),
            (false, true) => self.a.adds_imm(sf, h, h, 1),
            (true, true) => self.a.subs_imm(sf, h, h, 1),
        }
        self.post_write(h);
        if lo == 0 {
            self.st.fl = Fs::Dead;
            self.st.nz = None;
            return Ok(());
        }
        let rec = Rec {
            node: self.cur,
            kind: if dec { DEC } else { INC },
            size: s,
            res: Loc::R(h),
            s1: if dec {
                Loc::Add(h, Src::I(1))
            } else {
                Loc::Sub(h, Src::I(1))
            },
            s2: Loc::I(1),
        };
        self.set_fl(if others {
            Fs::IncDec(rec, cf)
        } else {
            Fs::CfOnly(cf)
        })?;
        if fs {
            self.st.nz = Some((rec, Cs::Junk));
        }
        Ok(())
    }

    fn imul(&mut self, i: &Inst) -> Result<(), Fail> {
        let Operand::Gpr {
            num,
            size: s @ (4 | 8),
        } = i.ops[0]
        else {
            return Err(self.fail("IMUL form"));
        };
        if self.live_out[self.cur as usize] & ARITH != 0 {
            return Err(self.fail("IMUL flags"));
        }
        let sf = s == 8;
        let (x, y) = match i.ops[2] {
            Operand::Imm(v) => {
                let Src::R(x) = self.src(&i.ops[1], s, X9)? else {
                    return Err(self.fail("IMUL form"));
                };
                self.a.mov_imm(sf, X10, v as u64 & mask(s));
                (x, X10)
            }
            _ => {
                let y = self.src(&i.ops[1], s, X10)?;
                let y = self.src_reg(y, s, X10);
                (gp(num), y)
            }
        };
        let h = gp(num);
        self.pre_write(h)?;
        self.a.mul(sf, h, x, y);
        self.post_write(h);
        self.st.fl = Fs::Dead;
        Ok(())
    }

    fn shift(&mut self, i: &Inst) -> Result<(), Fail> {
        let (
            Operand::Gpr {
                num,
                size: s @ (4 | 8),
            },
            Operand::Imm(c),
        ) = (i.ops[0], i.ops[1])
        else {
            return Err(self.fail("shift form"));
        };
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        let h = gp(num);
        let sf = s == 8;
        let bits = 8 * s as u32;
        let cnt = (c as u32) & (bits - 1);
        if cnt == 0 {
            if !sf {
                self.pre_write(h)?;
                self.a.mov(false, h, h);
                self.post_write(h);
            }
            return Ok(());
        }
        let lo = self.live_out[self.cur as usize] & ARITH;
        let rot = matches!(i.op, Op::Rol | Op::Ror);
        let rol = i.op == Op::Rol;
        // the operand before the shift, for the record
        let mut orig = None;
        if lo != 0 && !rot {
            // (a shift writes every flag: the lazy registers are free)
            self.a.mov(true, FS1, h);
            orig = Some(FS1);
        }
        self.pre_write(h)?;
        match i.op {
            Op::Shl => self.a.lsl_imm(sf, h, h, cnt),
            Op::Shr => self.a.lsr_imm(sf, h, h, cnt),
            Op::Sar => self.a.asr_imm(sf, h, h, cnt),
            _ => {
                let k = if rol { (bits - cnt) % bits } else { cnt % bits };
                if k != 0 {
                    self.a.extr(sf, h, h, h, k);
                }
            }
        }
        self.post_write(h);
        if lo == 0 {
            self.st.fl = Fs::Dead;
            self.st.nz = None;
            return Ok(());
        }
        if !rot {
            let kind = match i.op {
                Op::Shl => SHL,
                Op::Shr => SHR,
                _ => SAR,
            };
            self.set_fl(Fs::Lazy(Rec {
                node: self.cur,
                kind,
                size: s,
                res: Loc::R(h),
                s1: Loc::R(orig.unwrap()),
                s2: Loc::I(cnt as u64),
            }))?;
            self.st.nz = None;
            return Ok(());
        }
        if lo & (fl::CF | fl::OF) == 0 {
            // CF and OF dead: the other flags stay as they were
            return Ok(());
        }
        let top = if rol { 0 } else { 8 * s - 1 };
        if lo & !fl::CF == 0 {
            self.st.fl = Fs::CfOnly(Cf::Bit(h, top));
            self.st.nz = None;
            return Ok(());
        }
        let Fs::Lazy(base) = self.st.fl else {
            return Err(self.fail("rotate after this producer"));
        };
        self.st.fl = Fs::Rot {
            base,
            res: h,
            rol,
            size: s,
        };
        Ok(())
    }

    fn push(&mut self, i: &Inst) -> Result<(), Fail> {
        let w = self.word();
        if i.size != w {
            return Err(self.fail("PUSH size"));
        }
        let v = self.src(&i.ops[0], w, X9)?;
        let known = match v {
            Src::I(c) => Some(Slot::Imm(c as u64 & mask(w))),
            Src::R(r) if stable(r) && r != RSP => Some(Slot::Reg(r)),
            _ => None,
        };
        let r = self.src_reg(v, w, X9);
        self.st.delta -= w as i64;
        let d = self.st.delta;
        self.access(false, false, w, r, RSP, d)?;
        self.slot_put(d, w, known);
        Ok(())
    }

    fn pop(&mut self, i: &Inst) -> Result<(), Fail> {
        let w = self.word();
        let Operand::Gpr { num, size } = i.ops[0] else {
            return Err(self.fail("POP form"));
        };
        if size != w {
            return Err(self.fail("POP form"));
        }
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        let h = gp(num);
        let m = Mem {
            base: 4,
            index: NO_REG,
            scale: 0,
            disp: 0,
            seg: Seg::None,
            size: w,
            addr32: self.env.bits32,
        };
        self.pre_write(h)?;
        self.load(w, h, &m)?;
        self.post_write(h);
        self.st.delta += w as i64;
        Ok(())
    }

    /// LEAVE (32-bit code): ESP = EBP, then POP EBP. With EBP known as x15 + fp only the offset
    /// moves; else [EBP] is loaded before anything is written (a fault there is raised with
    /// the instruction's start state, deopt_prefix), then ESP and EBP are written.
    fn leave(&mut self, i: &Inst) -> Result<(), Fail> {
        if !self.env.bits32 || i.size != 4 {
            return Err(self.fail("LEAVE form"));
        }
        let ebp = gp(5);
        let at = |base: u8| Mem {
            base,
            index: NO_REG,
            scale: 0,
            disp: 0,
            seg: Seg::None,
            size: 4,
            addr32: true,
        };
        if let Some(k) = self.st.fp {
            self.st.delta = k;
            self.pre_write(ebp)?;
            self.load(4, ebp, &at(4))?;
            self.post_write(ebp);
            self.st.delta += 4;
            return Ok(());
        }
        self.load(4, X9, &at(5))?;
        self.pre_write(RSP)?;
        self.add32(RSP, ebp, 4);
        self.st.delta = 0;
        self.post_write(RSP);
        self.pre_write(ebp)?;
        self.a.mov(false, ebp, X9);
        self.post_write(ebp);
        Ok(())
    }

    fn call(&mut self, i: &Inst) -> Result<Option<u32>, Fail> {
        let ra = self.next_rip();
        if self.r.p.func
            && self.r.p.nodes[self.cur as usize].callout
            && self.env.cfg.t2f_callout_on()
        {
            return self.call_out(i.target, ra);
        }
        let ctx = self.call_ctx(self.r.ctx(self.cur), i, ra);
        self.push_ra(ra)?;
        self.to(ctx, i.target)
    }

    /// A call the function profile let tier 1 make (docs/designs/x86-t2-func.md §8.6): tier 1's
    /// CALL (the return address pushed, the flags the callee reads in tier 1's form, RSP in x15,
    /// the ring entry of (ra, the continuation), a link slot's BL to the callee), then the
    /// continuation, where the callee's RET lands through the ring: a NOP (a drop makes it a
    /// branch to a dispatch exit at ra: a thread's ring keeps the address until it next sees the
    /// epoch), then tier 1's block-entry state (flags as tier 1's RET leaves them, its lazy
    /// record; no known slot; RSP delta 0). Only the ring reaches it: no table entry, so a
    /// return that misses the ring runs tier 1 at ra.
    fn call_out(&mut self, target: u64, ra: u64) -> Result<Option<u32>, Fail> {
        self.push_ra(ra)?;
        let live = self.exit_live(target);
        // (NZCV-CARRIER: the callee is tier 1's, entered with the carrier, and returns to the
        // continuation with it, as tier 1's call_return)
        let carry = self.call_state(live)?;
        self.guest_addr(X9, ra);
        debug_assert_eq!(X9, crate::jit::T0);
        translate::ring_push_words(&mut self.a, &self.env.cfg, 0);
        // the link request (x30: the slot + 4, the BL's return address)
        let req = self.cold(|s| {
            let at = s.a.pos();
            if carry {
                // (not linked yet: out to Rust, which reads the record)
                s.a.mrs_nzcv(FS2);
                s.a.movz(true, FOP, NZCV_OP as u32, 0);
            }
            if s.env.link {
                s.a.sub_imm(true, X17, BASE, 4);
                s.a.orr_imm(true, X17, X17, EXIT_LINK);
            } else {
                s.a.movz(true, X17, 0, 0);
            }
            s.a.mov_imm(true, X16, target);
            s.b_abs(false, s.env.exit);
            Ok(at)
        })?;
        self.br_cold(0x9400_0000, req);
        self.cont(ra)
    }

    /// Tier 1's state for a callee or a return target entered from here (as an exit leaves
    /// it): the flags in live in tier 1's form (the carrier under NZCV-CARRIER), RSP back in x15
    /// (delta 0), no known slot. x11 survives it (helper_bl). Returns whether the carrier was
    /// written.
    fn call_state(&mut self, live: u64) -> Result<bool, Fail> {
        let fl = self.st.fl;
        let carry = self.env.cfg.carrier_on() && live & ARITH != 0;
        self.materialize(live)?;
        self.rsp_norm();
        self.st.delta = 0;
        self.st.slots.clear();
        if carry {
            self.carrier_exit(fl);
        }
        Ok(carry)
    }

    /// A call of the helper stub with the host function in `slot` for this instruction: a BL,
    /// which takes x30 (BASE, set again after it), x12 (AD), NZCV and the caller-saved scratch
    /// registers; x11 is kept on the host stack across it (a frame exit's return address, an
    /// indirect call-out's target).
    fn helper_bl(&mut self, slot: HostSlot) {
        self.a.stp_pre(X11, X11, a64::SP, -16);
        self.a.ldr_uoff(8, X9, TBL, slot.off());
        self.a.mov_imm(true, X10, self.rip());
        self.b_abs(true, self.env.helper);
        self.a.ldr_post(X11, a64::SP, 16);
        self.a.mov_imm(true, BASE, self.head());
        self.st.ad = None;
        self.st.nz = None;
    }

    /// A call-out's continuation at the current position, where the callee's RET lands through
    /// the ring (§8.6, §9 item 9): a NOP (a drop makes it a branch to a dispatch exit at ra),
    /// then tier 1's block-entry state, and on at ra in the CALL's context.
    fn cont(&mut self, ra: u64) -> Result<Option<u32>, Fail> {
        let carrier = self.env.cfg.carrier_on();
        let cont = self.a.pos();
        self.a.e(a64::NOP);
        let exit = self.cold(|s| {
            let at = s.a.pos();
            if carrier {
                s.a.mrs_nzcv(FS2);
                s.a.movz(true, FOP, NZCV_OP as u32, 0);
            }
            s.a.mov_imm(true, X16, ra);
            s.a.movz(true, X17, 0, 0);
            s.b_abs(false, s.env.exit);
            Ok(at)
        })?;
        if carrier {
            // (the region reads tier 1's record form: the carrier's, as at the region's entry)
            self.a.mrs_nzcv(FS2);
            self.a.movz(true, FOP, NZCV_OP as u32, 0);
        }
        self.conts.push((cont, exit));
        self.bounds.push((cont as u32, ra));
        self.st = St {
            delta: 0,
            fl: Fs::Canon,
            nz: None,
            slots: Vec::new(),
            ad: None,
            fp: None,
        };
        self.a.mov_imm(true, BASE, self.head());
        self.count(C_CONT);
        if self.fp {
            self.mxcsr_check(ra, ARITH, C_BRANCH)?;
        }
        self.to(Some(self.r.ctx(self.cur)), ra)
    }

    /// The return address pushed (the store is kept; its slot is known).
    fn push_ra(&mut self, ra: u64) -> Result<(), Fail> {
        let w = self.word();
        self.guest_addr(X9, ra);
        self.st.delta -= w as i64;
        let d = self.st.delta;
        self.access(false, false, w, X9, RSP, d)?;
        self.slot_put(d, w, Some(Slot::Imm(ra)));
        Ok(())
    }

    /// CALL/JMP through a register or memory: a guard per target the profile saw, in
    /// frequency order; none: back to tier 1 at the instruction.
    fn indirect(&mut self, i: &Inst) -> Result<Option<u32>, Fail> {
        let call = i.op == Op::CallInd;
        let w = self.word();
        let rip = self.rip();
        let c = self.r.ctx(self.cur);
        // (Config::t2func_icall: a CALL the function profile called out falls through its
        // guards into tier 1's indirect CALL, call_out_ind, and never misses)
        let out = call
            && self.r.p.func
            && self.r.p.nodes[self.cur as usize].callout
            && self.env.cfg.t2f_icall_on();
        let src = match i.ops[0] {
            Operand::Gpr { num: 4, .. } => return Err(self.fail("branch through RSP")),
            Operand::Gpr { num, size } if size == w => {
                self.a.mov(true, X11, gp(num));
                Some(gp(num))
            }
            Operand::Mem(m) => {
                self.load(w, X11, &m)?;
                None
            }
            _ => return Err(self.fail("indirect operand")),
        };
        let miss = if out {
            None
        } else {
            let miss = self.exit_stub(rip, self.live_in[self.cur as usize], C_GUARD)?;
            // A CALL's push below stores the return address before the guards: through memory,
            // the slot is saved first and a miss puts it back, so tier 1, which runs the CALL
            // again, reads what the operand read, however much of the slot it covers and
            // whatever register addressed it (`call *-8(%rsp)`, `call *-4(%rsp)`)
            Some(if call && matches!(i.ops[0], Operand::Mem(_)) {
                let d = self.st.delta - w as i64;
                self.access(true, false, w, X10, RSP, d)?;
                self.cold(|s| {
                    let at = s.a.pos();
                    s.add_const(X17, RSP, d);
                    s.a.str_uoff(w, X10, X17, 0);
                    let p = s.a.pos();
                    s.a.b(p, miss);
                    Ok(at)
                })?
            } else {
                miss
            })
        };
        let ra = self.next_rip();
        let ctx = if call {
            self.push_ra(ra)?;
            self.ctx_call(c, ra)
        } else {
            Some(c)
        };
        let targets: Vec<u32> = self
            .r
            .succ(self.cur)
            .into_iter()
            .filter(|t| t.1)
            .map(|t| t.0)
            .filter(|&t| Some(self.r.ctx(t)) == ctx && !self.r.leaves(self.cur, Some(t)))
            .collect();
        if !targets.is_empty() {
            self.a.sub(true, X16, X11, BASE);
        }
        let last = targets.len();
        for (k, t) in targets.into_iter().enumerate() {
            let d = self.r.rip(t).wrapping_sub(self.head()) as i64;
            let reg = if d == 0 {
                X16
            } else if (-(1 << 24) + 1..1 << 24).contains(&d) {
                self.add_const(X17, X16, -d);
                X17
            } else {
                self.a.mov_imm(true, X17, self.r.rip(t));
                self.a.sub(true, X17, X11, X17);
                X17
            };
            let v = self.version(t)?;
            self.n_guards += 1;
            if k + 1 == last
                && let Some(miss) = miss
            {
                // the last guard: CBNZ to the miss, its target next
                self.br_cold(0xB500_0000 | reg, miss);
                if self.vers[v as usize].pos.is_some() {
                    self.br_ver(0x1400_0000, v);
                    return Ok(None);
                }
                return Ok(Some(v));
            }
            self.br_ver(0xB400_0000 | reg, v);
        }
        match miss {
            Some(miss) => {
                self.br_cold(0x1400_0000, miss);
                Ok(None)
            }
            None => self.call_out_ind(src, ra),
        }
    }

    /// An indirect CALL the function profile let tier 1 make (Config::t2func_icall, §10), its
    /// return address pushed and its target in x11 (and in the guest register src, if one):
    /// tier 1's indirect CALL from the region (every flag in tier 1's form, the callee being
    /// unknown; x16 = the target; the ring entry and x30 = the continuation; tier 1's table
    /// probe and BLR; a probe miss to the indirect stub, as tier 1's ind_miss), then the
    /// continuation (L::cont).
    fn call_out_ind(&mut self, src: Option<R>, ra: u64) -> Result<Option<u32>, Fail> {
        // (the flags tier 1 makes its form at an indirect CALL: every one where they cross calls,
        // else what it reads there)
        let live = if self.env.bits32 || self.env.cfg.x64_flags_calls {
            ARITH
        } else {
            self.exit_live(self.rip())
        };
        self.call_state(live)?;
        self.count(C_ICALL);
        if self.env.cfg.count_ind {
            // (Config::count_ind: tier 1's ring push and probe count, so this one does too)
            crate::jit::ic::count(&mut self.a, &crate::jit::ic::RING_PUSHES);
            crate::jit::ic::count(&mut self.a, &crate::jit::ic::PROBES);
        }
        self.a.mov(true, X16, src.unwrap_or(X11));
        self.guest_addr(X9, ra);
        debug_assert_eq!(X9, crate::jit::T0);
        // ring push, ADR x30 (the continuation, as tier 1's ind_miss leaves it for the indirect
        // stub), probe, BLR, continuation
        let probe = translate::TABLE_PROBE_WORDS;
        translate::ring_push_words(&mut self.a, &self.env.cfg, 1 + probe);
        let adr = self.a.pos();
        self.a.adr(30, 4 * (1 + probe + 1));
        let p = translate::table_probe_words(&mut self.a, self.env.cfg.carrier_on());
        debug_assert_eq!(self.a.pos(), adr + 4 * (1 + probe as usize));
        let miss = self.cold(|s| {
            let at = s.a.pos();
            s.b_abs(false, s.env.indirect);
            Ok(at)
        })?;
        self.to_cold.push((p, miss));
        self.a.blr(X10);
        debug_assert_eq!(X10, crate::jit::T1);
        self.cont(ra)
    }

    /// A RET out of a function region's frame (Config::t2func_ret, §10): tier 1's RET in the
    /// region. The return address is loaded first (into x11; the load's deopt record is the
    /// RET's start), then the flags tier 1 reads at the RET in its form, RSP popped, the ring's
    /// top entry popped and compared with the address, and RET to its host; a miss goes to the
    /// indirect stub with x16 = the address, as tier 1's RET.
    fn frame_exit(&mut self, i: &Inst) -> Result<Option<u32>, Fail> {
        let pop = match i.ops[0] {
            Operand::Imm(n) => n,
            _ => 0,
        };
        let w = self.word();
        let live = self.exit_live(self.rip());
        let d = self.st.delta;
        self.access(true, false, w, X11, RSP, d)?;
        self.st.delta += w as i64 + pop;
        self.call_state(live)?;
        self.count(C_RET);
        // (x16 = the return address on both paths: every ring host is entered with it, the
        // call-out resume stub's exit takes it as the rip, and the indirect stub's miss too)
        if self.env.cfg.count_ind {
            crate::jit::ic::count(&mut self.a, &crate::jit::ic::RING_POPS);
        }
        self.a.mov(true, X16, X11);
        translate::ring_pop_words(&mut self.a, &self.env.cfg);
        let p = if self.env.cfg.carrier_on() {
            // (NZCV-CARRIER: transfer code leaves NZCV alone)
            self.a.eor(true, X17, X9, X16);
            self.a.cbz_fwd(true, true, X17)
        } else {
            self.a.cmp(true, X9, X16);
            self.a.bcond_fwd(Cond::Ne)
        };
        self.a.ret_reg(X10);
        let miss = self.cold(|s| {
            let at = s.a.pos();
            if s.env.counters != 0 {
                s.count(C_RET_MISS);
                s.a.mov(true, X16, X11);
            }
            s.b_abs(false, s.env.indirect);
            Ok(at)
        })?;
        self.to_cold.push((p, miss));
        Ok(None)
    }

    fn ret(&mut self, i: &Inst) -> Result<Option<u32>, Fail> {
        let Some((up, ra)) = self.ctx_ret(self.r.ctx(self.cur)) else {
            if self.r.p.func && self.env.cfg.t2f_ret_on() {
                return self.frame_exit(i);
            }
            return Err(self.fail("return out of the region's frame"));
        };
        let pop = match i.ops[0] {
            Operand::Imm(n) => n,
            _ => 0,
        };
        let w = self.word();
        let d = self.st.delta;
        let known = self
            .st
            .slots
            .iter()
            .any(|s| s.0 == d && s.1 == w && s.2 == Slot::Imm(ra));
        if known {
            self.n_fwd += 1;
            if self.ret_join && self.ret_joined() {
                super::T2_RET_JOIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        } else if !self.ret_guarded(self.cur) {
            return Err(self.fail(RET_GUARD));
        } else {
            let miss = self.exit_stub(self.rip(), self.live_in[self.cur as usize], C_GUARD)?;
            self.access(true, false, w, X16, RSP, d)?;
            self.guest_diff(X16, X16, ra);
            self.br_cold(0xB500_0000 | X16, miss);
            self.n_guards += 1;
        }
        self.st.delta += w as i64 + pop;
        self.to(Some(up), ra)
    }

    fn jcc(&mut self, i: &Inst) -> Result<Option<u32>, Fail> {
        let c = Some(self.r.ctx(self.cur));
        let (t, f) = (i.target, self.next_rip());
        let find = |s: &Self, rip| s.r.find(s.r.ctx(s.cur), rip);
        let (ts, fs) = (find(self, t), find(self, f));
        let (te, fe) = (self.r.leaves(self.cur, ts), self.r.leaves(self.cur, fs));
        let latch = [ts, fs]
            .iter()
            .any(|&m| m.is_some_and(|m| self.latch.contains(&(self.cur, m))));
        if te && fe {
            self.exit_fence();
            self.safe_point(self.rip(), self.live_in[self.cur as usize])?;
            self.exit_checked = true;
            self.latch_done = true;
        } else if latch {
            // (Config::t2_poll: a back edge's check, before the test; it is the other edge's
            // loop-exit check too where that needs no barrier, else that edge gets its own)
            self.safe_point(self.rip(), self.live_in[self.cur as usize])?;
            self.latch_done = true;
            self.exit_checked = !self.fence_needed();
        }
        let test = self.test(i.cc, true)?;
        let count = |s: &Self, m: Option<u32>| {
            m.and_then(|m| s.r.p.nodes[s.cur as usize].succ.iter().find(|e| e.0 == m))
                .map_or(0, |e| e.1)
        };
        // a successor already placed (a loop's back edge) is the conditional branch's target;
        // else fall through to the hotter compiled successor
        let mut placed = |m: Option<u32>| -> Result<bool, Fail> {
            match m {
                Some(m) => {
                    let v = self.version(m)?;
                    Ok(self.vers[v as usize].pos.is_some())
                }
                None => Ok(false),
            }
        };
        let (tp, fp) = (placed(ts)?, placed(fs)?);
        let fall_t = match (ts, fs, tp, fp) {
            _ if te != fe => te,
            (_, _, true, false) => false,
            (_, _, false, true) => true,
            (Some(_), None, ..) => true,
            (None, ..) => false,
            (Some(_), Some(_), ..) => count(self, ts) > count(self, fs),
        };
        let word = |when: bool| match test {
            Test::C(cond) => 0x5400_0000 | (if when { cond } else { cond.invert() }) as u32,
            Test::Z { nz, sf, r } => {
                (if sf { 0xB400_0000 } else { 0x3400_0000 }) | ((nz == when) as u32) << 24 | r
            }
        };
        // an edge leaving a loop falls through, to its check in Self::to; when both leave one,
        // the check above (at the branch, before its test) covers them
        if fall_t {
            self.br_to(word(false), c, f)?;
            self.to(c, t)
        } else {
            self.br_to(word(true), c, t)?;
            self.to(c, f)
        }
    }

    /// The exit edge of a loop inside the region, to rip (node s): a safe point after the
    /// loads that decided the exit (DMB ISHLD orders them before its PENDING load). A thread
    /// waiting in the loop for another thread that rewrites the code after it and then lets it
    /// go (a spin on a flag) leaves here once the writer's drop kicked it
    /// (Jit::invalidate_blocks_inner, for a live region Jit::t2_dropped reported)
    /// instead of running the old code that follows the loop, as tier 1 does through the
    /// links the drop restored. The edges are those that leave the natural loop of one of the
    /// region's back edges (Region::leaves), in every version of the loop (peeled ones too):
    /// one check per loop exit, none per iteration. An indirect branch's target that leaves a
    /// loop is not guarded: it goes through the dispatcher.
    fn loop_exit_check(&mut self, rip: u64, s: Option<u32>) -> Result<(), Fail> {
        let live = match s {
            Some(s) => self.live_in[s as usize],
            None => self.exit_live(rip),
        };
        self.exit_fence();
        self.safe_point(rip, live)
    }

    /// Config::t2_ret_fwd's counter: the callee returning now has a join (a header or a node
    /// several edges reach), so its return slot may have crossed one.
    fn ret_joined(&self) -> bool {
        let c = self.r.ctx(self.cur);
        self.r
            .order
            .iter()
            .any(|&n| n != 0 && self.r.ctx(n) == c && self.r.join(n))
    }

    /// The barrier before a loop exit's safe-point check: DMB ISHLD orders the loads that
    /// decided the exit before its PENDING load, which hardware TSO does already (load-load
    /// order), so Config::t2_poll leaves it out there.
    fn exit_fence(&mut self) {
        if self.fence_needed() {
            self.a.dmb_ishld();
        }
    }

    fn fence_needed(&self) -> bool {
        !(self.env.cfg.t2_poll && self.env.cfg.tso == Tso::Hardware)
    }

    /// Config::t2_poll's plan holds the region edge from the current node to s (indirect
    /// branches' targets excepted: their sources keep the header's check).
    fn poll_edge_planned(&self, s: Option<u32>) -> bool {
        !self.env.cfg.t2_poll
            || self.is_indirect(self.cur)
            || s.is_none_or(|s| self.succs(self.cur).contains(&s))
    }

    fn is_indirect(&self, u: u32) -> bool {
        matches!(self.r.inst(u).op, Op::CallInd | Op::JmpInd)
    }

    /// The compiled nodes the code of node u may go to, as the lowering finds them (its
    /// profiled successors and every target it looks up), for Self::poll_plan.
    fn succs(&self, u: u32) -> Vec<u32> {
        let i = *self.r.inst(u);
        let c = self.r.ctx(u);
        let next = self.r.rip(u) + i.len as u64;
        let mut v: Vec<u32> = self.r.p.nodes[u as usize]
            .succ
            .iter()
            .map(|e| e.0)
            .filter(|&s| self.r.pos[s as usize] != NONE)
            .collect();
        let mut at = |ctx: Option<u32>, rip: u64| {
            if let Some(s) = ctx.and_then(|c| self.r.find(c, rip)) {
                v.push(s);
            }
        };
        match i.op {
            Op::Jcc => {
                at(Some(c), i.target);
                at(Some(c), next);
            }
            Op::Jmp => at(Some(c), i.target),
            Op::Call => at(self.call_ctx(c, &i, next), i.target),
            Op::Ret => {
                if let Some((up, ra)) = self.ctx_ret(c) {
                    at(Some(up), ra);
                }
            }
            Op::CallInd | Op::JmpInd => {}
            _ => at(Some(c), next),
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Config::t2_poll: where each loop's safe-point check goes. Every cycle of the region's
    /// code contains an edge back in layout order (u -> h, h at or before u), so a check on
    /// each such edge, or at h, or on another edge or node of every path from h back to u,
    /// bounds the time between checks, as one per header does. Headers are taken innermost
    /// first: a header's check goes (Covered) when every path from it to each back edge's
    /// source within that edge's loop (the nodes that reach the source without passing h)
    /// passes a check already kept (an inner header's, a kept back edge's source, an edge that
    /// leaves a loop: Self::to's loop-exit check). A kept check moves to the back edges'
    /// sources (Latch: the end of each, before a Jcc's test), so the paths that enter the loop
    /// and leave it without coming back pay none, unless a source is an indirect branch (its
    /// guards) or is in an SSE run (no safe point inside one): then it stays at h (Header).
    fn poll_plan(&mut self) {
        let r = self.r;
        let n = r.p.nodes.len();
        let pos = &r.pos;
        let order = r.order.clone();
        let rm = self.run_member.clone();
        let succ: Vec<Vec<u32>> = (0..n as u32)
            .map(|u| {
                if pos[u as usize] == NONE {
                    Vec::new()
                } else {
                    self.succs(u)
                }
            })
            .collect();
        let mut pred: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut back = Vec::new();
        for &u in &order {
            for &s in &succ[u as usize] {
                pred[s as usize].push(u);
                if pos[s as usize] <= pos[u as usize] {
                    back.push((u, s));
                }
            }
        }
        let indirect = |u: u32| matches!(r.inst(u).op, Op::CallInd | Op::JmpInd);
        let edge_checked = |x: u32, y: u32| !indirect(x) && !rm[x as usize] && r.leaves(x, Some(y));
        // each back edge's loop: the nodes that reach its source without passing its header
        let body = |u: u32, h: u32| {
            let mut b = vec![false; n];
            let mut work = vec![u];
            while let Some(x) = work.pop() {
                if x == h || b[x as usize] {
                    continue;
                }
                b[x as usize] = true;
                work.extend_from_slice(&pred[x as usize]);
            }
            b
        };
        let mut heads: Vec<(usize, u32)> = Vec::new();
        for &(u, h) in &back {
            let size = body(u, h).iter().filter(|&&x| x).count();
            match heads.iter_mut().find(|e| e.1 == h) {
                Some(e) => e.0 += size,
                None => heads.push((size, h)),
            }
        }
        heads.sort_unstable();
        let mut poll = vec![Poll::No; n];
        let mut checked = vec![false; n];
        for &(_, h) in &heads {
            let edges: Vec<u32> = back.iter().filter(|e| e.1 == h).map(|e| e.0).collect();
            let covered = edges.iter().all(|&u| {
                if checked[u as usize] || edge_checked(u, h) {
                    return true;
                }
                if u == h {
                    return false;
                }
                let b = body(u, h);
                let mut seen = vec![false; n];
                let mut work = vec![h];
                while let Some(x) = work.pop() {
                    for &y in &succ[x as usize] {
                        if edge_checked(x, y) || y == h || !b[y as usize] {
                            continue;
                        }
                        if y == u {
                            return false;
                        }
                        if seen[y as usize] || checked[y as usize] {
                            continue;
                        }
                        seen[y as usize] = true;
                        work.push(y);
                    }
                }
                true
            });
            let k = if covered {
                &super::T2POLL_COVERED
            } else {
                &super::T2POLL_LATCH
            };
            k.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            poll[h as usize] = if covered {
                Poll::Covered
            } else if edges.iter().any(|&u| indirect(u) || rm[u as usize]) {
                checked[h as usize] = true;
                Poll::Header
            } else {
                for &u in &edges {
                    checked[u as usize] = true;
                    self.latch.push((u, h));
                }
                Poll::Latch
            };
        }
        self.poll = poll;
    }

    fn setcc(&mut self, i: &Inst) -> Result<(), Fail> {
        let Test::C(cond) = self.test(i.cc, false)? else {
            unreachable!()
        };
        self.a.cset(false, X9, cond);
        match i.ops[0] {
            Operand::Gpr { num, size: 1 } => self.set_gpr(num, 1, X9),
            Operand::Mem(m) => self.store(1, X9, &m, None),
            _ => Err(self.fail("SETcc operand")),
        }
    }

    fn cmov(&mut self, i: &Inst) -> Result<(), Fail> {
        let Operand::Gpr {
            num,
            size: s @ (4 | 8),
        } = i.ops[0]
        else {
            return Err(self.fail("CMOVcc operand"));
        };
        if num == 4 {
            return Err(self.fail("RSP written"));
        }
        let Src::R(v) = self.src(&i.ops[1], s, X10)? else {
            return Err(self.fail("CMOVcc operand"));
        };
        let Test::C(cond) = self.test(i.cc, false)? else {
            unreachable!()
        };
        let h = gp(num);
        self.pre_write(h)?;
        self.a.csel(s == 8, h, v, h, cond);
        self.post_write(h);
        Ok(())
    }

    // ---- SSE runs ----

    fn run_mut(&mut self) -> &mut Run {
        self.run.as_mut().expect("inside an SSE run")
    }

    /// The exit to the run's first instruction (its registers untouched until the run ends).
    fn run_back(&mut self, start: u32) -> Result<usize, Fail> {
        if let Some(c) = self.run_mut().back {
            return Ok(c);
        }
        let live = self.live_in[start as usize];
        let rip = self.r.rip(start);
        let c = self.exit_stub(rip, live, C_RUN)?;
        self.run_mut().back = Some(c);
        Ok(c)
    }

    fn vtemp(&mut self) -> Result<V, Fail> {
        let t = self.run_mut().next_t;
        if t >= VTN {
            return Err(self.fail("SSE run too long"));
        }
        self.run_mut().next_t += 1;
        Ok(t)
    }

    /// v into the screen's accumulator: a lane that holds a NaN keeps it, the others take v's
    /// (FCMEQ + BIT, VSCR clobbered; not FMAX, which on a thread in the x86-64 compatibility
    /// mode returns the second operand when either is a NaN and raises IOC for a quiet one:
    /// nanprobe).
    fn fold(&mut self, v: V) {
        if self.run_mut().acc {
            self.a.fcmeq_v(false, VSCR, VACC, VACC);
            self.a.bit(VACC, v, VSCR);
        } else {
            self.a.vmov(VACC, v);
            self.run_mut().acc = true;
        }
    }

    /// v is about to be overwritten: a pending result in it goes into the screen first.
    fn overwrite(&mut self, v: V) {
        let r = self.run_mut();
        if let Some(k) = r.pending.iter().position(|p| p.0 == v) {
            r.pending.remove(k);
            self.fold(v);
        }
    }

    /// v is an operand of a NaN-propagating operation whose result is screened (full: in
    /// every lane, else lane 0 only).
    fn consumed(&mut self, v: V, full: bool) {
        let r = self.run_mut();
        r.pending.retain(|p| !(p.0 == v && (full || !p.1)));
    }

    /// XMM register x's full value.
    fn xfull(&mut self, x: u8) -> Result<V, Fail> {
        let c = self.run_mut().cur[x as usize];
        let Some(l) = c.lane else {
            return Ok(c.full);
        };
        let t = self.vtemp()?;
        self.a.vmov(t, c.full);
        self.a.ins(4, t, 0, l, 0);
        self.run_mut().cur[x as usize] = XLoc {
            full: t,
            lane: None,
        };
        Ok(t)
    }

    fn xlane0(&mut self, x: u8) -> V {
        let c = self.run_mut().cur[x as usize];
        c.lane.unwrap_or(c.full)
    }

    /// Where a new full value of x goes.
    fn xdest(&mut self, x: u8) -> Result<V, Fail> {
        if self.run_mut().ren & (1 << x) == 0 {
            // (Config::shuf_single: the registers holding a copy of x's home keep it)
            self.unshare(x as V, x)?;
            self.run_mut().cur[x as usize] = XLoc {
                full: x as V,
                lane: None,
            };
            return Ok(x as V);
        }
        let c = self.run_mut().cur[x as usize];
        if c.full == x as V {
            // (Config::shuf_single: x leaves its home, which the run's end writes)
            self.unshare(x as V, x)?;
        }
        let t = if c.full >= VT0 && c.lane.is_none() && self.sharers(c.full, x) == 0 {
            c.full
        } else {
            self.vtemp()?
        };
        self.run_mut().cur[x as usize] = XLoc {
            full: t,
            lane: None,
        };
        Ok(t)
    }

    /// x's lane 0 becomes lane 0 of t.
    fn xlane(&mut self, x: u8, t: V) -> Result<(), Fail> {
        if self.run_mut().ren & (1 << x) == 0 {
            // (Config::shuf_single: x may hold a copy of another register; its home is
            // written in place, so it gets the value first, and its sharers keep theirs)
            let c = self.run_mut().cur[x as usize].full;
            if c != x as V {
                self.a.vmov(x as V, c);
                self.run_mut().cur[x as usize] = XLoc {
                    full: x as V,
                    lane: None,
                };
            }
            self.unshare(x as V, x)?;
            self.overwrite(x as V);
            self.a.ins(4, x as V, 0, t, 0);
        } else {
            if self.run_mut().cur[x as usize].full == x as V {
                // (Config::shuf_single: the run's end writes x's home)
                self.unshare(x as V, x)?;
            }
            self.run_mut().cur[x as usize].lane = Some(t);
        }
        Ok(())
    }

    /// Config::shuf_single: the XMM registers other than x whose value is in v (in full or in
    /// lane 0), as a mask; none without the switch (no register shares a location then).
    fn sharers(&mut self, v: V, x: u8) -> u32 {
        let r = self.run_mut();
        (0..16u8)
            .filter(|&w| {
                w != x && (r.cur[w as usize].full == v || r.cur[w as usize].lane == Some(v))
            })
            .fold(0, |m, w| m | 1 << w)
    }

    /// Config::shuf_single: v is about to change: the other registers holding their value in
    /// it get their own copy, in their home when the run does not rename them (nothing else is
    /// there: a home is shared only while its register holds its value there), else in a
    /// temporary.
    fn unshare(&mut self, v: V, x: u8) -> Result<(), Fail> {
        let m = self.sharers(v, x);
        for w in (0..16u8).filter(|w| m & 1 << w != 0) {
            let c = self.run_mut().cur[w as usize];
            let ren = self.run_mut().ren & 1 << w != 0;
            let full = if c.full == v {
                let t = if ren { self.vtemp()? } else { w as V };
                self.a.vmov(t, v);
                t
            } else {
                c.full
            };
            let lane = if c.lane == Some(v) {
                let t = self.vtemp()?;
                self.a.vmov(t, v);
                Some(t)
            } else {
                c.lane
            };
            self.run_mut().cur[w as usize] = XLoc { full, lane };
        }
        Ok(())
    }

    /// A 16-byte operand: a register's value, or memory (alignment as asked) into a temporary.
    fn xsrc(&mut self, o: &Operand, align: bool) -> Result<V, Fail> {
        match *o {
            Operand::Xmm(s) => self.xfull(s),
            Operand::Mem(m) => {
                let t = self.vtemp()?;
                let (b, off) = self.addr(&m)?;
                if align {
                    let start = self.run_mut().start;
                    let (b, off) = self.align_at(b, off, Some(start))?;
                    self.access(true, true, 16, t, b, off)?;
                } else {
                    self.access(true, true, 16, t, b, off)?;
                }
                Ok(t)
            }
            _ => Err(self.fail("SSE operand")),
        }
    }

    fn sse_run(&mut self, i: &Inst) -> Result<(), Fail> {
        let Operand::Xmm(x) = i.ops[0] else {
            return Err(self.fail("SSE destination"));
        };
        match i.op {
            Op::MovX { aligned } if matches!(i.ops[1], Operand::Mem(_)) => {
                let Operand::Mem(m) = i.ops[1] else {
                    unreachable!()
                };
                let d = self.xdest(x)?;
                self.overwrite(d);
                let (b, off) = self.addr(&m)?;
                if aligned {
                    let start = self.run_mut().start;
                    let (b, off) = self.align_at(b, off, Some(start))?;
                    self.access(true, true, 16, d, b, off)?;
                } else {
                    self.access(true, true, 16, d, b, off)?;
                }
            }
            // Config::shuf_single: a copy between registers costs nothing: x names s's
            // location until one of them changes (unshare); its home is shared no longer
            Op::MovX { .. } if self.env.cfg.shuf_single => {
                let s = self.xsrc(&i.ops[1], false)?;
                let old = self.run_mut().cur[x as usize];
                if old.full != s || old.lane.is_some() {
                    if old.full == x as V {
                        self.unshare(x as V, x)?;
                    }
                    self.overwrite(old.full);
                    self.run_mut().cur[x as usize] = XLoc {
                        full: s,
                        lane: None,
                    };
                }
            }
            Op::MovX { .. } => {
                let s = self.xsrc(&i.ops[1], false)?;
                let d = self.xdest(x)?;
                if d != s {
                    self.overwrite(d);
                    self.a.vmov(d, s);
                }
            }
            Op::Movss => match i.ops[1] {
                Operand::Mem(m) => {
                    let d = self.xdest(x)?;
                    self.overwrite(d);
                    self.vload(4, d, &m)?;
                }
                Operand::Xmm(s) => {
                    let s0 = self.xlane0(s);
                    let t = self.vtemp()?;
                    // FMOV st, ss0 (lane 0, the rest zero)
                    self.a.e(0x1E20_4000 | s0 << 5 | t);
                    self.xlane(x, t)?;
                }
                _ => return Err(self.fail("MOVSS form")),
            },
            Op::Fp(op, FpTy::Ps) => {
                let b = self.xsrc(&i.ops[1], true)?;
                let a = self.xfull(x)?;
                self.consumed(a, true);
                self.consumed(b, true);
                let d = self.xdest(x)?;
                self.overwrite(d);
                match op {
                    FpOp::Add => self.a.fadd_v(false, d, a, b),
                    FpOp::Sub => self.a.fsub_v(false, d, a, b),
                    FpOp::Mul => self.a.fmul_v(false, d, a, b),
                    _ => self.a.fdiv_v(false, d, a, b),
                }
                if self.env.cfg.exact_nan {
                    self.run_mut().pending.push((d, true));
                }
            }
            Op::Fp(op, FpTy::Ss) => {
                let b = match i.ops[1] {
                    Operand::Xmm(s) => self.xlane0(s),
                    Operand::Mem(m) => {
                        let t = self.vtemp()?;
                        self.vload(4, t, &m)?;
                        t
                    }
                    _ => return Err(self.fail("scalar SSE operand")),
                };
                let a = self.xlane0(x);
                self.consumed(a, false);
                self.consumed(b, false);
                let t = self.vtemp()?;
                match op {
                    FpOp::Add => self.a.fadd_s(false, t, a, b),
                    FpOp::Sub => self.a.fsub_s(false, t, a, b),
                    FpOp::Mul => self.a.fmul_s(false, t, a, b),
                    _ => self.a.fdiv_s(false, t, a, b),
                }
                self.xlane(x, t)?;
                if self.env.cfg.exact_nan {
                    self.run_mut().pending.push((t, false));
                }
            }
            Op::Shufps => {
                let Operand::Imm(imm) = i.ops[2] else {
                    return Err(self.fail("SHUFPS form"));
                };
                let imm = imm as u32 & 0xff;
                let b = self.xsrc(&i.ops[1], true)?;
                let a = self.xfull(x)?;
                let sel = [imm & 3, (imm >> 2) & 3, (imm >> 4) & 3, imm >> 6];
                let perm = a == b && {
                    let mut s = sel;
                    s.sort_unstable();
                    s == [0, 1, 2, 3]
                };
                let was_pending = perm && self.run_mut().pending.iter().any(|p| p.0 == a && p.1);
                if perm {
                    self.consumed(a, true);
                }
                if a == b && self.env.cfg.shuf_single {
                    // Config::shuf_single: a permute of one register (or of two holding one
                    // value) in the fewest words, into the destination when it is another one
                    let d = self.xdest(x)?;
                    self.overwrite(d);
                    let t = if d == a { self.vtemp()? } else { d };
                    self.a.lanes4(d, a, imm, t);
                    if was_pending {
                        self.run_mut().pending.push((d, true));
                    }
                } else if a == b && imm == 0x1b {
                    let d = self.xdest(x)?;
                    self.overwrite(d);
                    // REV64 then EXT #8: the four lanes reversed
                    self.a.e(0x4EA0_0800 | a << 5 | d);
                    self.a.ext(d, d, d, 8);
                    if was_pending {
                        self.run_mut().pending.push((d, true));
                    }
                } else {
                    let t = self.vtemp()?;
                    for (k, &s) in sel.iter().enumerate() {
                        self.a.ins(4, t, k as u32, if k < 2 { a } else { b }, s);
                    }
                    let d = self.xdest(x)?;
                    self.overwrite(d);
                    self.a.vmov(d, t);
                    if was_pending {
                        self.run_mut().pending.push((d, true));
                    }
                }
            }
            Op::Pi(p) => {
                if p == Pi::Xor && i.ops[1] == i.ops[0] {
                    let d = self.xdest(x)?;
                    self.overwrite(d);
                    self.a.vzero(d);
                    return Ok(());
                }
                let b = self.xsrc(&i.ops[1], true)?;
                let a = self.xfull(x)?;
                let d = self.xdest(x)?;
                self.overwrite(d);
                match p {
                    Pi::Xor => self.a.veor(d, a, b),
                    Pi::And => self.a.vand(d, a, b),
                    Pi::Or => self.a.vorr(d, a, b),
                    _ => self.a.vbic(d, b, a),
                }
            }
            _ => return Err(self.fail("SSE instruction")),
        }
        Ok(())
    }

    /// The run's end: one NaN screen of its results, then the renamed registers home.
    fn close_run(&mut self) -> Result<(), Fail> {
        let start = self.run_mut().start;
        let mut ps: Vec<V> = self.run_mut().pending.drain(..).map(|p| p.0).collect();
        let acc = self.run_mut().acc;
        let screen = if acc {
            for p in ps {
                self.fold(p);
            }
            Some(VACC)
        } else if ps.len() >= 2 {
            // (the first pair as any_nan2: p0's NaN lanes, p1's others)
            self.a.fcmeq_v(false, VACC, ps[0], ps[0]);
            self.a.bsl(VACC, ps[1], ps[0]);
            self.run_mut().acc = true;
            for &p in &ps[2..] {
                self.fold(p);
            }
            Some(VACC)
        } else {
            ps.pop()
        };
        if let Some(v) = screen {
            self.nz_clobber()?;
            let nan = self.a.nan_lanes(self.env.cfg.afp, false, VSCR, v);
            let c = self.run_back(start)?;
            self.br_cold(0x5400_0000 | nan as u32, c);
            self.n_screens += 1;
        }
        let cur = self.run_mut().cur;
        for (x, c) in cur.iter().enumerate() {
            if c.full != x as V {
                self.a.vmov(x as V, c.full);
            }
            if let Some(l) = c.lane {
                self.a.ins(4, x as V, 0, l, 0);
            }
        }
        self.run = None;
        Ok(())
    }
}

/// What a main-code word may change, for deopt_prefix: (the general register it may write,
/// whether it may set NZCV, whether it stores to memory, calls or writes back a base register
/// (a pre- or post-indexed load or store: two registers)). Conservative: a form not
/// recognized below writes its Rd field and NZCV.
fn word_effects(w: u32) -> (Option<R>, bool, bool) {
    let rd = w & 31;
    let rd = (rd != 31).then_some(rd);
    match (w >> 25) & 0xf {
        // data processing, immediate: ADDS/SUBS (imm) and ANDS (imm) set NZCV
        0b1000 | 0b1001 => {
            let addsub = (w >> 23) & 0x3f == 0b100010;
            let logic = (w >> 23) & 0x3f == 0b100100;
            let s = (addsub && w & (1 << 29) != 0) || (logic && (w >> 29) & 3 == 3);
            (rd, s, false)
        }
        // branches, exception generation, system
        0b1010 | 0b1011 => {
            if w & 0xfc00_0000 == 0x9400_0000 || w & 0xffff_fc1f == 0xd63f_0000 {
                (None, true, true)
            } else if w & 0xffc0_0000 == 0xd500_0000 {
                (rd, true, false)
            } else {
                (None, false, false)
            }
        }
        // data processing, register
        0b0101 | 0b1101 => {
            let op = (w >> 21) & 0xff;
            let s = w & (1 << 29) != 0;
            match (w >> 24) & 0x1f {
                0b01010 => (rd, (w >> 29) & 3 == 3, false),
                0b01011 => (rd, s, false),
                _ if op == 0b1101_0000 => (rd, s, false),
                // CCMP/CCMN: NZCV only
                _ if op == 0b1101_0010 => (None, true, false),
                _ => (rd, true, false),
            }
        }
        // loads and stores
        0b0100 | 0b0110 | 0b1100 | 0b1110 => {
            let vec = w & (1 << 26) != 0;
            match (w >> 27) & 7 {
                // LDR/STR (immediate, unscaled, register offset, pre- and post-indexed): opc in
                // 23:22; writeback when bits 24 and 21 are clear and bit 10 is set
                0b111 => {
                    let opc = (w >> 22) & 3;
                    let load = if vec { opc & 1 == 1 } else { opc != 0 };
                    let wb = w & (1 << 24 | 1 << 21) == 0 && w & (1 << 10) != 0;
                    if !load || wb {
                        (None, false, true)
                    } else if vec {
                        (None, false, false)
                    } else {
                        (Some(w & 31), false, false)
                    }
                }
                // LDP/STP: writeback when bit 23 is set (post-index 01, pre-index 11 in 24:23)
                0b101 if w & (1 << 22) != 0 && !vec => (Some(w & 31), false, true),
                0b101 if w & (1 << 22) != 0 && w & (1 << 23) == 0 => (None, false, false),
                _ => (None, true, true),
            }
        }
        // SIMD and floating point (FCMP sets NZCV; FMOV/UMOV write a general register)
        _ => (rd, true, false),
    }
}

/// Why a guest memory access cannot get a deopt record to the start of its instruction
/// (design 10.1), given the main-code words the instruction emitted before it and the flags
/// at its start (live: tier 1 reads some there); None: it can. The stub writes the start
/// state from the registers as they are at the fault, so before the access the instruction
/// may not have stored, called, written a guest register (RSP included) or a register the
/// start flags name, nor set NZCV while a carry is kept in host C.
fn deopt_prefix(words: &[u32], fl: &Fs, live: bool) -> Option<&'static str> {
    let refs = if live { fs_refs(fl) } else { Vec::new() };
    let host_c = live && host_cf(fl).is_some();
    for &w in words {
        let (rd, nzcv, bad) = word_effects(w);
        if bad {
            return Some("access after a store or call in one instruction");
        }
        if let Some(r) = rd
            && (GP.contains(&r) || refs.contains(&r))
        {
            return Some("access after a register write in one instruction");
        }
        if nzcv && host_c {
            return Some("access after NZCV changed under a carry in host C");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// reaches() takes each branch kind's field as retarget patches it: B imm26, TBZ imm14,
    /// B.cond and CBZ imm19, both ways, to the last word in reach and the first past it.
    #[test]
    fn reaches_matches_retarget_fields() {
        let at = 1 << 28;
        for (w, bits, field) in [
            (0x1400_0000u32, 25, 0x03ff_ffffu32),
            (0x3600_0000, 13, 0x7_ffe0),
            (0x3700_0000, 13, 0x7_ffe0),
            (0x5400_0001, 18, 0xff_ffe0),
            (0xb400_0010, 18, 0xff_ffe0),
            (0x3500_0010, 18, 0xff_ffe0),
        ] {
            let far = 4usize << bits;
            assert!(reaches(w, at, at + far - 4), "{w:#x} forward");
            assert!(!reaches(w, at, at + far), "{w:#x} forward past");
            assert!(reaches(w, at, at - far), "{w:#x} back");
            assert!(!reaches(w, at, at - far - 4), "{w:#x} back past");
            assert_eq!(
                retarget(w, at, at + far - 4) & !field,
                w & !field,
                "{w:#x} kind kept"
            );
        }
    }

    /// The construction rule deopt_prefix checks (review of the plan, (e)): the words an
    /// instruction emits before its access, as the assembler wrote them (raw words included).
    #[test]
    fn deopt_prefix_rule() {
        let host_c = Fs::CfOnly(Cf::Host(true));
        const CFINV: u32 = 0xd500_401f;
        const ADCS: u32 = 0xba01_0010; // adcs x16, x0, x1
        const SUBS: u32 = 0xf100_0630; // subs x16, x17, #1
        const LDR: u32 = 0xf940_0230; // ldr x16, [x17]
        const STR: u32 = 0xf900_0230; // str x16, [x17]
        const BL: u32 = 0x9400_0002;
        const ADD_R8: u32 = 0x9100_0442; // add x2, x2, #1 (guest R8)
        for w in [CFINV, ADCS, SUBS] {
            assert!(
                deopt_prefix(&[w], &host_c, true).is_some(),
                "{w:#x} under host C"
            );
            assert!(
                deopt_prefix(&[w], &host_c, false).is_none(),
                "{w:#x}, no flag live"
            );
            assert!(
                deopt_prefix(&[w], &Fs::Canon, true).is_none(),
                "{w:#x}, CF not in C"
            );
        }
        assert!(deopt_prefix(&[LDR], &host_c, true).is_none());
        assert!(deopt_prefix(&[STR], &Fs::Dead, false).is_some());
        assert!(deopt_prefix(&[BL], &Fs::Dead, false).is_some());
        assert_eq!(GP[8], 2);
        assert!(deopt_prefix(&[ADD_R8], &Fs::Dead, false).is_some());
        assert!(deopt_prefix(&[LDR, ADD_R8], &Fs::Dead, false).is_some());
        // pre- and post-indexed forms write their base register back
        const LDUR: u32 = 0xf85f_8230; // ldur x16, [x17, #-8]
        const LDR_POST: u32 = 0xf840_8630; // ldr x16, [x17], #8
        const LDR_PRE: u32 = 0xf840_8e30; // ldr x16, [x17, #8]!
        const LDR_Q_POST: u32 = 0x3cc1_0620; // ldr q0, [x17], #16
        const LDP_Q: u32 = 0xad40_8620; // ldp q0, q1, [x17, #16]
        const LDP_Q_PRE: u32 = 0xadc0_8620; // ldp q0, q1, [x17, #16]!
        for w in [LDUR, LDP_Q] {
            assert!(deopt_prefix(&[w], &Fs::Dead, false).is_none(), "{w:#x}");
        }
        for w in [LDR_POST, LDR_PRE, LDR_Q_POST, LDP_Q_PRE] {
            assert!(deopt_prefix(&[w], &Fs::Dead, false).is_some(), "{w:#x}");
        }
    }
}
