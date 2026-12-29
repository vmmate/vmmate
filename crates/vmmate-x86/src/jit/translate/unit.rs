//! Function units (TIER3 WP-D, `Config::unit_cap`, `VMMATE_X86_UNIT`; docs/designs/x86-unit.md):
//! a function, or as much of it as the extent and the cap allow, translated as one tier-1
//! translation with internal loops and joins.
//!
//! [`form_cfg`] decodes the unit's control-flow graph with the tier-1 decoder (edges inside the
//! extent, up to the cap). [`layout`] places its blocks in reverse postorder as the segments of
//! one translation, and the translator (translate.rs, REGION's machinery) emits them:
//! - an edge to a block with one predecessor carries the translator state (lazy-flag kind,
//!   NZCV, the YMM pool): a fall-through into the next segment, or a taken Jcc into an
//!   out-of-line segment translated from a copy of the state at the branch (REGION's paths);
//! - an edge to a join (two or more predecessors), a loop head or the entry is canonical in
//!   stage 1 ([`Canon`]): flags live there are in the lazy record (liveness runs over the
//!   unit's graph, so their producers store them), the pool is flushed, and the head assumes
//!   nothing; the edge is a plain B or B.cond;
//! - the target of a backward internal edge (its guest address at or below the branch's) gets
//!   the 2-word safe point: a cycle inside the unit, and a cycle through other translations that
//!   goes backward inside the unit, passes one, as tier 1's backward links pass the entry
//!   check (forward links skip it, Jit::link_entry);
//! - everything else leaves through an ordinary link slot.

use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// What to translate as a unit: its entry, the guest range its blocks may come from (None:
/// anywhere) and its cap in guest instructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnitPlan {
    pub entry: u64,
    pub extent: Option<Range<u64>>,
    pub cap: u32,
}

/// A unit's control-flow graph: its blocks (the entry first), their reverse postorder and its
/// loop heads (targets of retreating edges).
pub(crate) struct UnitCfg {
    pub blocks: Vec<UBlock>,
    pub rpo: Vec<u32>,
    pub loops: Vec<u32>,
}

/// One basic block of a unit: guest [start, end), its internal successors (`succ[0]` the
/// fall-through or an internal JMP's target, `succ[1]` an internal Jcc's taken target), where
/// its fall-through leaves the unit (`exit`), its predecessors (one entry per edge) and its
/// instructions with their bytes, and its inlined calls (`Config::call_inline_unit`, by index
/// in `insts`: the CALL, the callee's RET; the callee's instructions lie between them).
pub(crate) struct UBlock {
    pub start: u64,
    pub end: u64,
    pub succ: [Option<u32>; 2],
    pub exit: Option<u64>,
    pub preds: Vec<u32>,
    pub insts: Vec<(u64, Inst, [u8; 16])>,
    pub inl: Vec<(usize, usize)>,
}

impl UBlock {
    /// The address of the block's last instruction of its own: an inlined callee's RET ends
    /// the block where its CALL would.
    fn last_own(&self) -> u64 {
        let k = self.insts.len() - 1;
        let k = self.inl.iter().find(|s| s.1 == k).map_or(k, |s| s.0);
        self.insts[k].0
    }
}

/// Why no unit formed (the translation stays a block or a region; the bet memo's §3.1
/// refusals). Formation itself refuses with [`Refuse::Decode`] and [`Refuse::Single`]; the
/// page-state causes are WP-E's (`unitrt`), the gate in translate.rs keeps single-step and
/// entry-checked translations out before formation.
#[allow(
    dead_code,
    reason = "TIER3 stage 1 interface: WP-E refuses with the page-state causes"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refuse {
    /// Stage-1 stub: formation is not built yet.
    NotImplemented = 0,
    /// Single-step (trap flag) translation.
    SingleStep = 1,
    /// A page given up on (`smc`).
    GivenUp = 2,
    /// A page whose blocks check their bytes at entry.
    EntryChecked = 3,
    /// A page the SMC tracking does not cover.
    Untracked = 4,
    /// A page written since translation (`smc::written`).
    Written = 5,
    /// More guest instructions than the plan's cap, or more host code than [`host_max`].
    Cap = 6,
    /// The entry's own instruction cannot start a unit (unreadable, unverified, x87, MMX, POPF,
    /// an i386 direct native call).
    Decode = 7,
    /// One block (whether straight-line or a 1-block self-loop): plain tier-1 blocks already keep
    /// self-loops internal with LOOPSTEADY, ycache_loop, mmx_warm and FLAGS2.
    Single = 8,
}

const NREFUSE: usize = 9;

/// What a join or loop head may assume (stage 1: always canonical; WP-B and WP-C each
/// canonicalise their part).
pub(super) trait EdgeState: Clone {
    fn canon(&self, t: &mut Tr);
}

/// Stage 1's join state: the YMM pool flushed and nothing known (the lazy flags of the live
/// flags are stored by their producers, which liveness over the unit tells to).
#[derive(Clone, Copy)]
pub(super) struct Canon;

impl EdgeState for Canon {
    fn canon(&self, t: &mut Tr) {
        debug_assert!(!t.x87z, "a unit edge inside an x87 zone");
        debug_assert!(
            t.f2.is_none(),
            "a unit join head entered with pending flags"
        );
        assert!(
            t.cform.is_none(),
            "a unit join head entered with carrier cform"
        );
        t.yflush();
        t.known = None;
        t.nzcv = None;
        t.nz_cur = None;
        t.f2_nz = None;
        t.fop_stale = false;
        t.hi_zero = 0;
        t.yc = avx::YCache::new(t.cfg.vra);
        t.prev_fence = !t.cfg.rdtsc_plain;
        t.fence_adj = false;
        t.prev_rdtsc = false;
        t.mem_hint = None;
        t.ad_next = None;
        t.mbk = None;
        t.lane_a = None;
    }
}

/// Without function discovery, the extent around the entry a unit's blocks come from.
const WINDOW: u64 = 4096;

/// The host bytes a unit's body may reach before its translation is given up for a block or
/// region (translate.rs): its internal B.cond and safe-point CBNZ, and the tails `finish` places
/// after it (link slots, continuations, slow paths), reach 1 MiB at most.
const HOST_MAX: usize = 512 << 10;

/// The reach of a B.cond, CBZ/CBNZ or ADR into a unit's tails: its finished code stays below.
const HOST_REACH: usize = 1 << 20;

#[cfg(feature = "test-hooks")]
thread_local! {
    static HOST_MAX_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HOST_REACH_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FIXUP_REACH_TEST: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static NO_TAIL_DUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test hook: units formed on this thread copy no join ([`tail_dup`]), for A/B measurements.
#[cfg(feature = "test-hooks")]
pub fn set_unit_tail_dup(on: bool) {
    NO_TAIL_DUP.with(|c| c.set(!on));
}

/// Test hook: [`host_max`] on this thread (0: the default).
#[cfg(feature = "test-hooks")]
pub fn set_unit_host_max(bytes: usize) {
    HOST_MAX_TEST.with(|c| c.set(bytes));
}

/// [`HOST_MAX`] (or the test hook's value on this thread).
pub(super) fn host_max() -> usize {
    #[cfg(feature = "test-hooks")]
    if let n @ 1.. = HOST_MAX_TEST.with(|c| c.get()) {
        return n;
    }
    HOST_MAX
}

/// Test hook: [`host_reach`] on this thread (0: the default).
#[cfg(feature = "test-hooks")]
pub fn set_unit_host_reach(bytes: usize) {
    HOST_REACH_TEST.with(|c| c.set(bytes));
}

/// Test hook: [`fixup_reach`] on this thread, in words (0: the default).
#[cfg(feature = "test-hooks")]
pub fn set_unit_fixup_reach(words: i64) {
    FIXUP_REACH_TEST.with(|c| c.set(words));
}

/// The words a unit's B.cond/CBZ fixups reach (imm19: 1 << 18, or the test hook's value on this
/// thread); one past it is recorded (`Asm::soft_reach`) and the unit given up.
pub(super) fn fixup_reach() -> i64 {
    #[cfg(feature = "test-hooks")]
    if let n @ 1.. = FIXUP_REACH_TEST.with(|c| c.get()) {
        return n.min(1 << 18);
    }
    1 << 18
}

/// [`HOST_REACH`] (or the test hook's value on this thread).
pub(crate) fn host_reach() -> usize {
    #[cfg(feature = "test-hooks")]
    if let n @ 1.. = HOST_REACH_TEST.with(|c| c.get()) {
        return n;
    }
    HOST_REACH
}

/// Units translated, their blocks, their guest instructions, their joins and loop heads (heads
/// with a safe point), and the misses that formed none, by [`Refuse`] cause.
pub static UNITS_FORMED: AtomicU64 = AtomicU64::new(0);
pub static UNIT_BLOCKS: AtomicU64 = AtomicU64::new(0);
pub static UNIT_INSTS_FORMED: AtomicU64 = AtomicU64::new(0);
pub static UNIT_JOINS: AtomicU64 = AtomicU64::new(0);
pub static UNIT_LOOPS: AtomicU64 = AtomicU64::new(0);
pub static UNIT_REFUSED: [AtomicU64; NREFUSE] = [const { AtomicU64::new(0) }; NREFUSE];

/// The guest code a unit is formed from.
pub(crate) trait Code {
    /// The instruction at `a` and its bytes, or None when a unit must not hold it (the block
    /// before it leaves for it through a slot).
    fn inst(&mut self, a: u64) -> Option<(Inst, [u8; 16])>;
    /// A CALL or indirect CALL after which the block goes on (`Config::call_cont`, `call_next`).
    fn goes_on(&self, a: u64, i: &Inst) -> bool;
}

/// The unit's graph from `code`: every instruction reached from the entry through direct
/// edges inside the extent, at most `cap` of them, split into basic blocks.
pub(crate) fn form_with(
    code: &mut impl Code,
    p: &UnitPlan,
    bits32: bool,
) -> Result<UnitCfg, Refuse> {
    let inside = |a: u64| p.extent.as_ref().is_none_or(|e| e.contains(&a));
    let cap = (p.cap as usize).max(1);
    let mut insn: BTreeMap<u64, (Inst, [u8; 16], bool)> = BTreeMap::new();
    let mut leaders = BTreeSet::from([p.entry]);
    let mut work = VecDeque::from([p.entry]);
    while let Some(mut a) = work.pop_front() {
        loop {
            if insn.contains_key(&a) {
                // (two ways into it: it starts a block)
                leaders.insert(a);
                break;
            }
            if insn.len() >= cap || a != p.entry && !inside(a) {
                break;
            }
            let Some((i, b)) = code.inst(a) else {
                break;
            };
            let on = matches!(i.op, Op::Call | Op::CallInd) && code.goes_on(a, &i);
            insn.insert(a, (i, b, on));
            let next = a + i.len as u64;
            match i.op {
                Op::Jcc => {
                    if inside(i.target) && leaders.insert(i.target) {
                        work.push_back(i.target);
                    }
                    leaders.insert(next);
                }
                Op::Jmp => {
                    if inside(i.target) && leaders.insert(i.target) {
                        work.push_back(i.target);
                    }
                    break;
                }
                _ if on => {}
                _ if i.is_block_end() => break,
                _ => {}
            }
            a = next;
        }
    }
    if !insn.contains_key(&p.entry) {
        return Err(Refuse::Decode);
    }
    let starts: Vec<u64> = std::iter::once(p.entry)
        .chain(
            leaders
                .iter()
                .copied()
                .filter(|&l| l != p.entry && insn.contains_key(&l)),
        )
        .collect();
    let index: BTreeMap<u64, u32> = starts
        .iter()
        .enumerate()
        .map(|(k, &a)| (a, k as u32))
        .collect();
    let blocks: Vec<UBlock> = starts
        .iter()
        .map(|&start| {
            let mut insts = Vec::new();
            let mut a = start;
            loop {
                let (i, b, on) = insn[&a];
                insts.push((a, i, b));
                let next = a + i.len as u64;
                let fall = || match index.get(&next) {
                    Some(&x) => (Some(x), None),
                    None => (None, Some(next)),
                };
                let (f, t, exit) = match i.op {
                    Op::Jcc => {
                        let (f, exit) = fall();
                        (f, index.get(&i.target).copied(), exit)
                    }
                    Op::Jmp => (index.get(&i.target).copied(), None, None),
                    _ if !on && i.is_block_end() => (None, None, None),
                    _ if index.contains_key(&next) || !insn.contains_key(&next) => {
                        let (f, exit) = fall();
                        (f, None, exit)
                    }
                    _ => {
                        a = next;
                        continue;
                    }
                };
                break UBlock {
                    start,
                    end: next,
                    succ: [f, t],
                    exit,
                    preds: Vec::new(),
                    insts,
                    inl: Vec::new(),
                };
            }
        })
        .collect();
    let u = order(blocks);
    // Keep i386 unchanged (`len() == 1 && preds.is_empty()`). On x64, refuse single-block
    // non-loops and call-free 1-block entry self-loops (`blocks[0].preds == [0]` with no CALL),
    // where tier-1 LOOPSTEADY / ycache_loop / mmx_warm beat a unit, while a 1-block loop with a
    // CALL still forms so CALLINL-U can inline its callee.
    let has_call = u.blocks[0]
        .insts
        .iter()
        .any(|(_, i, _)| matches!(i.op, Op::Call | Op::CallInd));
    let refuse_single = if bits32 {
        u.blocks.len() == 1 && u.blocks[0].preds.is_empty()
    } else {
        (u.blocks.len() == 1 && u.blocks[0].preds.is_empty())
            || (u.blocks[0].preds == [0] && !has_call)
    };
    if refuse_single {
        return Err(Refuse::Single);
    }
    Ok(u)
}

/// `blocks` (the entry first) as a unit's graph: their predecessors (one per edge), their
/// reverse postorder and the loop heads.
fn order(mut blocks: Vec<UBlock>) -> UnitCfg {
    for b in &mut blocks {
        b.preds.clear();
    }
    for b in 0..blocks.len() {
        for s in blocks[b].succ.into_iter().flatten() {
            blocks[s as usize].preds.push(b as u32);
        }
    }
    // depth first from the entry, the taken edge before the fall-through (so the
    // fall-through follows its block in reverse postorder)
    let mut state = vec![0u8; blocks.len()];
    let mut post = Vec::with_capacity(blocks.len());
    let mut loops = BTreeSet::new();
    let mut stack: Vec<(u32, usize)> = vec![(0, 0)];
    state[0] = 1;
    while let Some(top) = stack.last_mut() {
        let b = top.0 as usize;
        if top.1 == 2 {
            state[b] = 2;
            post.push(top.0);
            stack.pop();
            continue;
        }
        let s = blocks[b].succ[1 - top.1];
        top.1 += 1;
        if let Some(s) = s {
            match state[s as usize] {
                0 => {
                    state[s as usize] = 1;
                    stack.push((s, 0));
                }
                1 => {
                    loops.insert(s);
                }
                _ => {}
            }
        }
    }
    post.reverse();
    UnitCfg {
        blocks,
        rpo: post,
        loops: loops.into_iter().collect(),
    }
}

/// The guest instructions of a join's tail ([`tail_dup`]) at most.
const TAIL_MAX: usize = 6;

/// A small join's tail is copied into each of its predecessors but the first (REGION's tail
/// duplication): a copy has one predecessor, so the state goes on into it (the lazy-flag kind, a
/// producer's flags in NZCV, the YMM pool) where the join would start canonical. A join is
/// copied when it is no loop head, all its edges go forward (a backward edge's target is a safe
/// head, canonical anyway), and its tail (the join and every block only the tail enters) holds
/// at most [`TAIL_MAX`] guest instructions; the edges leaving the tail reach heads that are
/// canonical already (joins, loop heads, the entry), so a copy adds no join. Copies take at most
/// `budget` guest instructions in all.
pub(crate) fn tail_dup(mut u: UnitCfg, mut budget: usize) -> UnitCfg {
    let n0 = u.blocks.len();
    for j in 1..n0 as u32 {
        let loop_head = |x: u32| x == 0 || u.loops.contains(&x);
        let b = &u.blocks[j as usize];
        let preds = b.preds.clone();
        if loop_head(j)
            || preds.len() < 2
            || preds.iter().any(|&p| {
                let pb = &u.blocks[p as usize];
                pb.insts[pb.insts.len() - 1].0 >= b.start || pb.succ[0] == pb.succ[1]
            })
        {
            continue;
        }
        let mut tail = vec![j];
        let mut size = 0;
        let mut k = 0;
        while k < tail.len() && size <= TAIL_MAX {
            let t = &u.blocks[tail[k] as usize];
            size += t.insts.len();
            for s in t.succ.into_iter().flatten() {
                if !loop_head(s) && u.blocks[s as usize].preds.len() == 1 {
                    tail.push(s);
                }
            }
            k += 1;
        }
        if size > TAIL_MAX || size * (preds.len() - 1) > budget {
            continue;
        }
        budget -= size * (preds.len() - 1);
        for &p in &preds[1..] {
            let base = u.blocks.len() as u32;
            let copy_of = |x: u32| tail.iter().position(|&t| t == x).map(|k| base + k as u32);
            for &t in &tail {
                let o = &u.blocks[t as usize];
                let c = UBlock {
                    start: o.start,
                    end: o.end,
                    succ: o.succ.map(|s| s.map(|s| copy_of(s).unwrap_or(s))),
                    exit: o.exit,
                    preds: Vec::new(),
                    insts: o.insts.clone(),
                    inl: o.inl.clone(),
                };
                u.blocks.push(c);
            }
            let pb = &mut u.blocks[p as usize];
            let e = if pb.succ[0] == Some(j) { 0 } else { 1 };
            pb.succ[e] = Some(base);
        }
        u = order(u.blocks);
    }
    u
}

/// The tier-1 translator's guest code, read as its decode loop reads it (translate.rs).
struct JitCode<'a> {
    jit: &'a Jit,
    entry: u64,
    win: crate::jit::xcopy::Window,
    probe: bool,
    ok_pages: [u64; 2],
}

impl Code for JitCode<'_> {
    fn inst(&mut self, a: u64) -> Option<(Inst, [u8; 16])> {
        let jit = self.jit;
        let cfg = &jit.cfg;
        // (and at a loop head tier 2 holds: its region stays in use; units over outer loops took
        // 4 of 7z-q1 i386's 35 tier-2 regions and cost it 2.9 %)
        if a != self.entry
            && (jit.is_exit(a)
                || jit.native_at(a).is_some()
                || cfg.spinwait && jit.spin_heads.contains(&a)
                || (jit.unit_t2_stop && jit.t2_holds(a)))
        {
            return None;
        }
        let mut avail = crate::decode::MAX_LEN;
        if self.probe {
            let (p0, p1) = (a >> 12, (a + crate::decode::MAX_LEN as u64 - 1) >> 12);
            if !self.ok_pages.contains(&p0) || !self.ok_pages.contains(&p1) {
                avail = crate::jit::code_avail(a);
                if avail == 0 {
                    return None;
                }
                if avail == crate::decode::MAX_LEN {
                    self.ok_pages = [p0, p1];
                }
            }
        }
        let mut buf = [0u8; 16];
        buf[..avail].copy_from_slice(self.win.bytes(a, avail)?);
        let i = crate::decode::decode_mode(&buf[..avail], a, cfg.bits32).ok()?;
        // what a unit does not hold (as a region: x87 zones, MMX runs, POPF's trap check, i386
        // direct native calls)
        if matches!(i.op, Op::X87(_) | Op::Popf)
            || crate::interp::mmx::is_mmx(&i)
            || matches!(i.op, Op::Call | Op::CallInd)
                && cfg.bits32
                && cfg.direct_native
                && (direct_site(jit, &i).is_some()
                    || jit.ahead_exec && i.op == Op::CallInd && pred_operand(&i))
        {
            return None;
        }
        let verified = |x: u64| jit.ahead_exec || crate::jit::exec::verified(x);
        if !verified(a) || !verified(a + i.len as u64 - 1) {
            return None;
        }
        if cfg.given_up_checks && crate::jit::smc::given_up_inst(a) {
            return None;
        }
        Some((i, buf))
    }

    fn goes_on(&self, a: u64, i: &Inst) -> bool {
        let cfg = &self.jit.cfg;
        let next = a + i.len as u64;
        cfg.call_next && i.op == Op::Call && i.target == next
            || cfg.call_cont
                && match i.op {
                    Op::Call => !(cfg.inline_ec && self.jit.is_native(i.target)),
                    Op::CallInd => true,
                    _ => false,
                }
    }
}

/// The unit planned at `rip` where function discovery knows nothing (`funcseed::plan_unit`'s
/// `Seeded::Unknown`): the code within [`WINDOW`] of the entry either way.
fn plan(rip: u64, cfg: &Config) -> UnitPlan {
    let top = if cfg.bits32 { 1 << 32 } else { u64::MAX };
    UnitPlan {
        entry: rip,
        extent: Some(rip.saturating_sub(WINDOW)..rip.saturating_add(WINDOW).min(top)),
        cap: cfg.unit_cap.min(crate::jit::UNIT_CAP_MAX),
    }
}

/// [`form_with`] over the translator's guest code, the extent clipped so a unit spans fewer
/// than half of `WIDE_PAGES` pages (as threaded jumps and regions do).
pub(crate) fn form_cfg(j: &Jit, p: &UnitPlan) -> Result<UnitCfg, Refuse> {
    let half = (crate::jit::WIDE_PAGES / 4 - 1) * 4096;
    let clip = p.entry.saturating_sub(half)..p.entry.saturating_add(half);
    let extent = match &p.extent {
        Some(e) => e.start.max(clip.start)..e.end.min(clip.end),
        None => clip,
    };
    let mut code = JitCode {
        jit: j,
        entry: p.entry,
        win: Default::default(),
        probe: crate::jit::fault::guest_faults_on(),
        ok_pages: [u64::MAX; 2],
    };
    let u = form_with(
        &mut code,
        &UnitPlan {
            entry: p.entry,
            extent: Some(extent),
            cap: p.cap,
        },
        j.cfg.bits32,
    )?;
    #[cfg(feature = "test-hooks")]
    if NO_TAIL_DUP.with(|c| c.get()) {
        return Ok(u);
    }
    Ok(tail_dup(u, p.cap as usize / 4))
}

/// CALLINL-U (`Config::call_inline_unit`, docs/designs/x86-callinl-unit.md): each direct CALL a
/// block goes on after, whose callee is a short leaf a block may hold ([`inl_leaf`], tier-1
/// CALLINL's scan), gets the callee's instructions after it in its block; the translator emits
/// the CALL as its push and the callee's RET as its pop and guard (`Inl`), and the block goes
/// on after it. Not a callee whose bytes the unit holds (its entry, its blocks, the call site:
/// recursion). The inlined instructions count against `cap` with the unit's own; a CALL's
/// copies (`tail_dup`'s, whose budget is its own) take its first copy's decision and cost no
/// room, so every copy of a CALL address is inlined or none is (the translator's flags_rw tells
/// inlined sites by address). The unit's extent with its callees stays
/// within WIDE_PAGES / 2 pages.
fn inline_leaves(jit: &mut Jit, u: &mut UnitCfg, cap: usize) -> Vec<u64> {
    let cfg = jit.cfg;
    let held: Vec<(u64, Inst, bool)> = u
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter().map(|&(a, i, _)| (a, i, false)))
        .collect();
    let own = held.iter().map(|x| x.0).collect::<BTreeSet<u64>>().len();
    let mut room = cap.saturating_sub(own);
    let (mut lo, mut hi) = held.iter().fold((u64::MAX, 0), |(l, h), (a, i, _)| {
        (l.min(*a), h.max(a + i.len as u64))
    });
    let mut win = crate::jit::xcopy::Window::default();
    let mut ok_pages = [u64::MAX; 2];
    let mut decided = BTreeMap::new();
    let mut inl_big = Vec::new();
    let mut local_big: BTreeMap<u64, u16> = BTreeMap::new();
    // Pre-count copies of each CALL address across the unit (tail_dup may duplicate a CALL):
    // every copy of a CALL address is inlined or none is, and all copies count against
    // `INL_COPIES_MAX`.
    let mut call_occ: BTreeMap<u64, u16> = BTreeMap::new();
    for b in &u.blocks {
        let goes_on = b.succ[0].is_some() || b.exit.is_some();
        for (idx, &(a, i, _)) in b.insts.iter().enumerate() {
            if i.op == Op::Call
                && i.target != a + i.len as u64
                && (idx + 1 < b.insts.len() || goes_on)
            {
                *call_occ.entry(a).or_insert(0) += 1;
            }
        }
    }
    for b in &mut u.blocks {
        let goes_on = b.succ[0].is_some() || b.exit.is_some();
        let mut k = 0;
        while k < b.insts.len() {
            let (a, i, _) = b.insts[k];
            k += 1;
            if i.op != Op::Call || i.target == a + i.len as u64 || k == b.insts.len() && !goes_on {
                continue;
            }
            let occ = call_occ.get(&a).copied().unwrap_or(1);
            let body = decided.entry(a).or_insert_with(|| {
                let copies = jit.inl_copies.get(&i.target).copied().unwrap_or(0)
                    + local_big.get(&i.target).copied().unwrap_or(0);
                let big_cap = if cfg.call_inline_big > 0
                    && copies.saturating_add(occ) <= crate::jit::INL_COPIES_MAX
                {
                    (cfg.call_inline_big as usize).min(room)
                } else {
                    0
                };
                let res = (room > 0)
                    .then(|| {
                        inl_leaf(
                            jit,
                            &cfg,
                            &mut win,
                            &mut ok_pages,
                            &held,
                            i.target,
                            room,
                            big_cap,
                            (lo, hi),
                            cfg.spinwait,
                        )
                    })
                    .flatten();
                if let Some((ref body, _)) = res {
                    for &(x, j, _) in body {
                        lo = lo.min(x);
                        hi = hi.max(x + j.len as u64);
                    }
                    room -= body.len();
                }
                res
            });
            let Some((body, big)) = body.clone() else {
                continue;
            };
            if big {
                inl_big.push(i.target);
                *local_big.entry(i.target).or_insert(0) += 1;
            }
            let n = body.len();
            b.inl.push((k - 1, k - 1 + n));
            b.insts.splice(k..k, body);
            k += n;
        }
    }
    inl_big
}

/// How a segment's fall-through (or its last instruction's internal JMP) goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edge {
    /// The last instruction leaves on its own (RET, an indirect or external jump, ...).
    None,
    /// Into the next segment, with the translator state.
    Carry,
    /// To a canonical head (a B, or nothing into the next segment).
    Join(usize),
    /// Out through a link slot to this address.
    Exit(u64),
}

/// How a segment starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Head {
    /// The unit's entry (offset 0: the translation's own safe point).
    Entry,
    /// The previous segment's state goes on (its one predecessor falls into it).
    Carry,
    /// The state after its one predecessor's Jcc (REGION's path).
    Path,
    /// Canonical; `safe`: a backward edge's target, with the safe point.
    Join { safe: bool },
}

/// A unit laid out as the segments of one translation (reverse postorder).
pub(super) struct Layout {
    pub insts: Vec<(u64, Inst, bool)>,
    pub bytes: Vec<[u8; 16]>,
    pub seg_start: Vec<usize>,
    /// The address after each segment's last instruction.
    pub seg_end: Vec<u64>,
    pub fall: Vec<Edge>,
    pub head: Vec<Head>,
    /// Per instruction: a Jcc's taken edge (every Jcc of a unit ends its segment).
    pub taken: Vec<Option<Taken>>,
    /// CALLINL-U: the inlined calls (the CALL's index, the callee's RET's; [`inline_leaves`]).
    pub inl: Vec<(usize, usize)>,
    /// CALLINL-U big leaves (`Config::call_inline_big`): big leaf addresses held by this unit.
    pub inl_big: Vec<u64>,
    pub lo: u64,
    pub hi: u64,
}

/// `u` laid out ([`Layout`]).
pub(super) fn layout(u: &UnitCfg) -> Layout {
    let mut seg = vec![usize::MAX; u.blocks.len()];
    for (s, &b) in u.rpo.iter().enumerate() {
        seg[b as usize] = s;
    }
    // per segment, its incoming edges: (from segment, a Jcc's taken edge), and whether one goes
    // backward (to an address at or below the branch's)
    let mut inc: Vec<Vec<(usize, bool)>> = vec![Vec::new(); u.rpo.len()];
    let mut back = vec![false; u.rpo.len()];
    for (b, blk) in u.blocks.iter().enumerate() {
        let from = blk.last_own();
        for (k, s) in blk.succ.iter().enumerate() {
            if let Some(s) = s {
                let t = seg[*s as usize];
                inc[t].push((seg[b], k == 1));
                back[t] |= u.blocks[*s as usize].start <= from;
            }
        }
    }
    let head: Vec<Head> = (0..u.rpo.len())
        .map(|s| {
            if s == 0 {
                return Head::Entry;
            }
            // (a retreating edge's target: its state is not known where it is placed)
            if back[s] || u.loops.contains(&u.rpo[s]) {
                return Head::Join { safe: back[s] };
            }
            match inc[s][..] {
                [(_, true)] => Head::Path,
                [(p, false)] if p + 1 == s => Head::Carry,
                _ => Head::Join { safe: false },
            }
        })
        .collect();
    let mut l = Layout {
        insts: Vec::new(),
        bytes: Vec::new(),
        seg_start: Vec::new(),
        seg_end: Vec::new(),
        fall: Vec::new(),
        head,
        taken: Vec::new(),
        inl: Vec::new(),
        inl_big: Vec::new(),
        lo: u64::MAX,
        hi: 0,
    };
    let to = |x: u32| seg[x as usize];
    for &b in &u.rpo {
        let blk = &u.blocks[b as usize];
        debug_assert_eq!(blk.insts[0].0, blk.start);
        let base = l.insts.len();
        l.inl
            .extend(blk.inl.iter().map(|&(c, r)| (base + c, base + r)));
        l.seg_start.push(l.insts.len());
        l.seg_end.push(blk.end);
        l.fall.push(match (blk.succ[0], blk.exit) {
            (Some(x), _) if l.head[to(x)] == Head::Carry => Edge::Carry,
            (Some(x), _) => Edge::Join(to(x)),
            (None, Some(a)) => Edge::Exit(a),
            (None, None) => Edge::None,
        });
        for (k, &(a, i, b)) in blk.insts.iter().enumerate() {
            l.insts.push((a, i, false));
            l.bytes.push(b);
            l.lo = l.lo.min(a);
            l.hi = l.hi.max(a + i.len as u64);
            l.taken
                .push(if k + 1 == blk.insts.len() && i.op == Op::Jcc {
                    Some(match blk.succ[1] {
                        Some(x) if l.head[to(x)] == Head::Path => Taken::Path(to(x)),
                        Some(x) => Taken::Join(to(x)),
                        None => Taken::Exit,
                    })
                } else {
                    None
                });
        }
    }
    l
}

/// The unit at `rip` laid out, or None (a block or region is translated): the unit tier's
/// entry from the translator's miss. Its plan comes from function discovery (WP-F,
/// jit/funcseed.rs): a function of an indexed image, or blocks where its index keeps them;
/// where discovery knows nothing, [`plan`]'s window.
/// Under hot-entry units (`Jit::unit_hot`, x86-unit.md §7) discovery is not asked: a hot entry
/// is mostly a loop head inside a function, where an index keeps blocks, and indexing cost more
/// footprint than the units themselves.
pub(super) fn form(jit: &mut Jit, rip: u64, inline: bool) -> Option<Layout> {
    use crate::jit::funcseed::{self, Seeded};
    let p = if jit.unit_hot {
        plan(rip, &jit.cfg)
    } else {
        match funcseed::plan_unit(jit, rip, &jit.cfg) {
            Seeded::Unit(p) => p,
            Seeded::Blocks => return None,
            Seeded::Unknown => plan(rip, &jit.cfg),
        }
    };
    match form_cfg(jit, &p) {
        Ok(mut u) => {
            // (Config::call_inline_unit; a unit whose callees reach a page the runtime refuses
            // forms without them)
            if inline {
                let u_big = inline_leaves(jit, &mut u, p.cap as usize);
                if u.blocks.iter().any(|b| !b.inl.is_empty()) {
                    let mut l = layout(&u);
                    l.inl_big = u_big;
                    // (uncounted: a refusal here is counted only if the plain unit's follows)
                    if jit.unit_refusal(rip, l.lo, l.hi, true).is_ok() {
                        return Some(l);
                    }
                    for b in &mut u.blocks {
                        for &(c, r) in b.inl.iter().rev() {
                            b.insts.drain(c + 1..=r);
                        }
                        b.inl.clear();
                    }
                }
            }
            let l = layout(&u);
            // (the runtime's gate on the unit's pages, staging and a vetoed entry: unitrt)
            jit.unit_allowed(rip, l.lo, l.hi).ok()?;
            Some(l)
        }
        Err(r) => {
            if counted() {
                UNIT_REFUSED[r as usize].fetch_add(1, Relaxed);
                // (one block and no internal edge is no refusal: most misses)
                if r != Refuse::Single {
                    super::super::unitrt::form_refused(r);
                }
            }
            None
        }
    }
}

impl Layout {
    pub(super) fn seg_last(&self, s: usize) -> usize {
        self.seg_start
            .get(s + 1)
            .copied()
            .unwrap_or(self.insts.len())
            - 1
    }

    /// Counts a translated unit ([`UNITS_FORMED`] and the rest).
    pub(super) fn count(&self) {
        UNITS_FORMED.fetch_add(1, Relaxed);
        UNIT_BLOCKS.fetch_add(self.seg_start.len() as u64, Relaxed);
        UNIT_INSTS_FORMED.fetch_add(self.insts.len() as u64, Relaxed);
        for h in &self.head {
            match h {
                Head::Join { safe: true } => UNIT_LOOPS.fetch_add(1, Relaxed),
                Head::Join { safe: false } => UNIT_JOINS.fetch_add(1, Relaxed),
                _ => 0,
            };
        }
    }

    /// Flag liveness over the unit's graph (a fixpoint: loops and joins), and which producers
    /// leave their flags in NZCV alone (REGION's rules; a canonical edge carries no NZCV, so
    /// the head it reaches must read no flag from it).
    pub(super) fn liveness(
        &self,
        jit: &mut Jit,
        cfg: &Config,
        flags_rw: &dyn Fn(&mut Jit, u64, &Inst) -> (u64, u64),
    ) -> (Vec<u64>, Vec<bool>, Vec<u64>) {
        let insts = &self.insts;
        let n = insts.len();
        let nseg = self.seg_start.len();
        let mut seg_of = vec![0usize; n];
        for s in 0..nseg {
            seg_of[self.seg_start[s]..=self.seg_last(s)].fill(s);
        }
        let flags_cross = cfg.bits32 || cfg.x64_flags_calls;
        // what each segment's end reads past the unit
        let fall_out: Vec<u64> = (0..nseg)
            .map(|s| {
                let (a, l, _) = insts[self.seg_last(s)];
                let next = a + l.len as u64;
                match self.fall[s] {
                    Edge::Exit(x) => jit.live_in(x, 2),
                    Edge::Carry | Edge::Join(_) => 0,
                    Edge::None => match l.op {
                        Op::Loop | Op::Loope | Op::Loopne | Op::Jrcxz => {
                            jit.live_in(l.target, 2) | jit.live_in(next, 2)
                        }
                        Op::Jmp => jit.live_in(l.target, 2),
                        Op::Ret if flags_cross => fl::ARITH,
                        Op::Call if flags_cross || l.target == next => jit.live_in(l.target, 2),
                        Op::CallInd if flags_cross => fl::ARITH,
                        Op::Call | Op::CallInd | Op::Ret if !crate::jit::probe::any() => 0,
                        _ if l.is_block_end() => fl::ARITH,
                        _ => jit.live_in(next, 2),
                    },
                }
            })
            .collect();
        let taken_out: Vec<u64> = (0..n)
            .map(|k| match self.taken[k] {
                Some(Taken::Exit) => jit.live_in(insts[k].1.target, 2),
                _ => 0,
            })
            .collect();
        let rw: Vec<(u64, u64)> = insts.iter().map(|(a, i, _)| flags_rw(jit, *a, i)).collect();
        let mut live_after = vec![0u64; n];
        let mut live_before = vec![0u64; n];
        loop {
            let mut changed = false;
            for k in (0..n).rev() {
                let s = seg_of[k];
                let after = if k == self.seg_last(s) {
                    let head = |x: usize| live_before[self.seg_start[x]];
                    fall_out[s]
                        | match self.fall[s] {
                            Edge::Carry => live_before[k + 1],
                            Edge::Join(x) => head(x),
                            _ => 0,
                        }
                        | match self.taken[k] {
                            Some(Taken::Path(x) | Taken::Join(x)) => head(x),
                            Some(Taken::Exit) => taken_out[k],
                            None => 0,
                        }
                } else {
                    live_before[k + 1]
                };
                live_after[k] = after;
                let before = (after & !rw[k].1) | rw[k].0;
                if before != live_before[k] {
                    live_before[k] = before;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // a Jcc that takes the producer's flags from NZCV (which it keeps for what follows)
        let nz_ok = |j: usize, kind: u64| {
            insts[j].1.op == Op::Jcc
                && !crate::jit::probe::at(insts[j].0)
                && nz_map(kind, insts[j].1.cc >> 1).is_some()
        };
        // every Jcc NZCV reaches from j0 reads it there, and nothing else reads the flags
        let chain = |j0: usize, kind: u64| -> bool {
            let mut work = vec![j0];
            let mut seen = vec![false; n];
            while let Some(j) = work.pop() {
                if std::mem::replace(&mut seen[j], true) {
                    continue;
                }
                let s = seg_of[j];
                if !nz_ok(j, kind) || j != self.seg_last(s) {
                    return false;
                }
                let mut carried = [usize::MAX; 2];
                match self.fall[s] {
                    Edge::Carry => carried[0] = j + 1,
                    Edge::Join(x) if live_before[self.seg_start[x]] != 0 => return false,
                    Edge::Exit(_) if fall_out[s] != 0 => return false,
                    Edge::None => return false,
                    _ => {}
                }
                match self.taken[j] {
                    Some(Taken::Path(x)) => carried[1] = self.seg_start[x],
                    Some(Taken::Join(x)) if live_before[self.seg_start[x]] != 0 => return false,
                    Some(Taken::Exit) if taken_out[j] != 0 => return false,
                    None => return false,
                    _ => {}
                }
                for f in carried.into_iter().filter(|&f| f != usize::MAX) {
                    if nz_ok(f, kind) {
                        work.push(f);
                    } else if live_before[f] != 0 {
                        return false;
                    }
                }
            }
            true
        };
        let elide = (0..n)
            .map(|k| {
                let Some(kind) = nzcv_kind(&insts[k].1, cfg) else {
                    return false;
                };
                if k == self.seg_last(seg_of[k]) || crate::jit::probe::at(insts[k + 1].0) {
                    return false;
                }
                let c = &insts[k + 1].1;
                // (as in a block: a fault's context, INC/DEC's CF)
                if c.ops.iter().any(|o| matches!(o, Operand::Mem(_))) {
                    return false;
                }
                if cfg.cf_into_incdec
                    && matches!(c.op, Op::Inc | Op::Dec)
                    && helper_ops().is_empty()
                {
                    return nz_map(kind, 1).is_some();
                }
                if cfg.carrier_on() && matches!(c.op, Op::Adc | Op::Sbb) && helper_ops().is_empty()
                {
                    return nz_map(kind, 1).is_some();
                }
                if c.op == Op::Jcc {
                    return chain(k + 1, kind);
                }
                matches!(c.op, Op::Setcc | Op::Cmov)
                    && live_after[k + 1] == 0
                    && nz_map(kind, c.cc >> 1).is_some()
            })
            .collect();
        let head_live: Vec<u64> = self.seg_start.iter().map(|&k| live_before[k]).collect();
        (live_after, elide, head_live)
    }
}

/// The emission state of a unit's translation: each segment's head (byte offset), branches
/// to heads not placed yet (offset, segment, a B.cond), the loop heads' safe points (the
/// CBNZ's offset, the head's guest address, whether entry flags are dead), and each segment
/// head's live-in flag mask.
pub(super) struct Emit {
    pos: Vec<Option<usize>>,
    fwd: Vec<(usize, usize, bool)>,
    safe: Vec<(usize, u64, bool)>,
    head_live: Vec<u64>,
    safe_head: Vec<bool>,
}

impl Emit {
    pub(super) fn new(l: &Layout, head_live: Vec<u64>) -> Emit {
        let nseg = l.seg_start.len();
        let safe_head = l
            .head
            .iter()
            .map(|h| matches!(h, Head::Entry | Head::Join { safe: true }))
            .collect();
        Emit {
            pos: vec![None; nseg],
            fwd: Vec::new(),
            safe: Vec::new(),
            head_live,
            safe_head,
        }
    }
}

fn pend_names_flag(p: flags2::Pend) -> bool {
    p.names(FOP) || p.names(FRES) || p.names(FS1) || p.names(FS2)
}

impl Tr<'_> {
    fn emit(&mut self) -> &mut Emit {
        self.un.as_mut().expect("a unit's translation")
    }

    /// Resolve a pending FLAGS2 record (`Config::unit_flags2`) at an unconditional edge into a
    /// canonical join head `s`. Canonicalise when the head reads flags, when the head has a safe
    /// point (so a `PENDING` suspend/context exit observes exact architectural EFLAGS), or when
    /// the pending record wrote any lazy-flag register (avoiding a torn `FOP`/`FS2` pair).
    fn unit_join_flags(&mut self, s: usize) {
        let head_live = self.emit().head_live[s];
        let safe = self.emit().safe_head[s];
        if head_live != 0 || safe || self.f2.is_some_and(pend_names_flag) {
            self.f2_canon();
        } else if self.f2.take().is_some() {
            self.f2_nz = None;
        }
        self.fop_clear_if_dirty();
    }

    /// Emit an unconditional branch to segment `s`'s head (offset 0 for entry, placed `pos[s]`,
    /// or a forward fixup).
    fn unit_jump(&mut self, s: usize) {
        let to = if s == 0 {
            self.loops = true;
            Some(0)
        } else {
            self.emit().pos[s]
        };
        let from = self.a.pos();
        match to {
            Some(to) => self.a.b(from, to),
            None => {
                self.a.e(0x1400_0000);
                self.emit().fwd.push((from, s, false));
            }
        }
    }

    /// An internal edge to segment `s`'s canonical head: the pool flushed, flags resolved for
    /// `head_live[s]`, then a B (or a B.cond `c`). The entry's head is offset 0, its safe point.
    pub(super) fn unit_branch(&mut self, c: Option<Cond>, s: usize, addr: u64, held: Option<u64>) {
        let nz_at = self.a.code.len();
        let head_live = self.emit().head_live[s];
        let safe = self.emit().safe_head[s];
        if c.is_none() {
            self.unit_join_flags(s);
        }
        self.yflush();
        if s == 0 && self.carrier && self.entry_live {
            // (NZCV-CARRIER: the entry's save after its safe point reads the carrier; the other
            // heads keep the record; with unit_flags2, carrier_keep writes the pending record on
            // the taken path and restores self.f2 for the fall-through; row 710 M1 / held3: pass
            // `held` only with a record to convert and no NZCV writer since `nz_at`)
            let held = held
                .filter(|_| (self.known.is_some() || self.f2.is_some()) && self.f2_nz_holds(nz_at));
            self.loops = true;
            let skip = c.map(|c| self.a.bcond_fwd(c.invert()));
            let was = self.carried;
            self.carrier_keep(None, held);
            self.carried = was;
            let from = self.a.pos();
            self.a.b(from, 0);
            if let Some(p) = skip {
                let here = self.a.pos();
                self.a.fix_bcond(p, here);
                if self.f2_unit() && self.sm && self.f2.is_some() {
                    self.bounds.push((here as u32, addr));
                    self.note_state();
                }
            }
            return;
        }
        if let (Some(cond), Some(p)) = (c, self.f2)
            && (head_live != 0 || safe || pend_names_flag(p))
        {
            // (OPT-X64 B2.1: resolve the pending record on the taken edge only, keeping self.f2
            // alive on the fall-through segment)
            let skip = self.a.bcond_fwd(cond.invert());
            let stale = self.fop_stale;
            self.f2_emit(p);
            self.unit_jump(s);
            let here = self.a.pos();
            self.a.fix_bcond(skip, here);
            self.fop_stale = stale;
            return;
        }
        // Any remaining stale FOP cannot be named by `self.f2` (above caught `pend_names_flag`),
        // so clearing once before `B.cond` preserves NZCV and protects both join `s` and fall-through.
        self.fop_clear_if_dirty();
        let to = if s == 0 {
            self.loops = true;
            Some(0)
        } else {
            self.emit().pos[s]
        };
        let from = self.a.pos();
        match (to, c) {
            (Some(to), Some(c)) => {
                debug_assert!(from - to < 1 << 20, "B.cond out of reach");
                self.a.bcond(c, from, to)
            }
            (Some(to), None) => self.a.b(from, to),
            (None, Some(c)) => {
                let p = self.a.bcond_fwd(c);
                self.emit().fwd.push((p, s, true));
            }
            (None, None) => {
                self.a.e(0x1400_0000);
                self.emit().fwd.push((from, s, false));
            }
        }
    }

    /// Segment `s - 1`'s fall-through, then segment `s`'s head, before `s`'s first instruction.
    pub(super) fn unit_seg(
        &mut self,
        l: &Layout,
        s: usize,
        dead: bool,
        path_in: &mut [Option<(usize, PathState)>],
    ) {
        self.unit_fall(l, s - 1);
        match l.head[s] {
            Head::Entry | Head::Carry => {}
            Head::Path => {
                let (bc, st) = path_in[s]
                    .take()
                    .expect("a path's fork is translated first");
                let here = self.a.pos();
                self.a.fix_bcond(bc, here);
                self.set_path_state(st);
            }
            Head::Join { safe } => {
                Canon.canon(self);
                let here = self.a.pos();
                let e = self.emit();
                e.pos[s] = Some(here);
                let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut e.fwd)
                    .into_iter()
                    .partition(|f| f.1 == s);
                e.fwd = later;
                for (p, _, cond) in now {
                    if cond {
                        self.a.fix_bcond(p, here);
                    } else {
                        self.a.patch(p, a64::b_word(p, here));
                    }
                }
                if safe {
                    // every cycle passes a safe point (as the entry's; a fault here would be
                    // the head instruction's)
                    let a = l.insts[l.seg_start[s]].0;
                    self.loops = true;
                    self.bounds.push((here as u32, a));
                    self.a.ldr_uoff(1, X16, ST, crate::state::off::PENDING);
                    let p = self.a.cbz_fwd(false, true, X16);
                    self.emit().safe.push((p, a, dead));
                }
            }
        }
    }

    /// A unit given up for a block or region (out of reach, translate.rs): its relocations,
    /// recorded reads and look-ahead dropped, and the helper instructions its code alone pointed
    /// at (`harena` past `harena0`, its length before the translation); counted as refused for
    /// its size.
    pub(super) fn unit_give_up(&mut self, harena0: usize, ahead0: usize) {
        self.drop_translation(harena0, ahead0);
        if counted() {
            UNIT_REFUSED[Refuse::Cap as usize].fetch_add(1, Relaxed);
            super::super::unitrt::refused(super::super::unitrt::Cause::Form);
        }
    }

    /// A translation given up to be made again: its buffers handed back (`Tr::give_back`), its
    /// recorded reads and look-ahead dropped, and the helper instructions its code alone pointed at (`harena` past
    /// `harena0`, its length before the translation).
    pub(super) fn drop_translation(&mut self, harena0: usize, ahead0: usize) {
        self.give_back();
        self.jit.dry_reset();
        self.jit.ahead.truncate(ahead0);
        self.jit.harena.truncate(harena0);
    }

    /// Segment `s`'s fall-through (or its internal JMP).
    pub(super) fn unit_fall(&mut self, l: &Layout, s: usize) {
        match l.fall[s] {
            Edge::None | Edge::Carry => {}
            Edge::Join(x) if x == s + 1 => {
                self.unit_join_flags(x);
                self.yflush();
            }
            Edge::Join(x) => self.unit_branch(None, x, l.insts[l.seg_last(s)].0, None),
            Edge::Exit(a) => {
                // Distinct bounds entry for the fall-through exit target when the preceding
                // bounds entry carries a non-canonical state record, so `slot(a)`'s
                // `state_point()` does not share the preceding Jcc's address at the same host
                // offset (`statemap::check` `STATEMAP_EAGER`), while keeping `bounds`
                // statemap-invariant when no state record is active (`STATEMAP_CHECK` pair 0).
                let last = self.bounds.len().wrapping_sub(1);
                if self.sm && self.states.last().is_some_and(|s| s.0 as usize == last) {
                    self.bounds.push((self.a.pos() as u32, a));
                    self.note_state();
                }
                let p = self.f2.take();
                self.f2_nz = None;
                let was_ek = self.exit_known;
                self.f2_exit(p, a);
                self.yflush();
                self.slot(a);
                self.exit_known = was_ek;
            }
        }
    }

    /// The loop heads' safe-point exits (as the entry's, [`Tr::finish`]).
    pub(super) fn unit_exits(&mut self) {
        let may_tear = self.may_tear();
        let Some(e) = self.un.as_mut() else {
            return;
        };
        debug_assert!(e.fwd.is_empty(), "a branch to a head never placed");
        debug_assert!(self.f2.is_none(), "safe-point stub with pending flags");
        for (p, a, dead) in std::mem::take(&mut e.safe) {
            let here = self.a.pos();
            self.a.fix_bcond(p, here);
            self.guest_imm(X16, a);
            // (dead safe join: tag X17 so the run loop resets FOP = MATERIALIZED in Rust)
            let why = if dead && may_tear {
                super::EXIT_CODE_DEAD
            } else {
                0
            };
            self.a.movz(true, X17, why as u32, 0);
            // (a join's flags are in the record)
            self.exit_into_rust(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// x64 code at `BASE` as a unit's guest code.
    struct Bytes(Vec<u8>);

    impl Code for Bytes {
        fn inst(&mut self, a: u64) -> Option<(Inst, [u8; 16])> {
            let o = a.checked_sub(BASE)? as usize;
            if o >= self.0.len() {
                return None;
            }
            let mut b = [0u8; 16];
            let n = (self.0.len() - o).min(15);
            b[..n].copy_from_slice(&self.0[o..o + n]);
            let i = crate::decode::decode_mode(&b[..n], a, false).ok()?;
            (!matches!(i.op, Op::X87(_) | Op::Popf)).then_some((i, b))
        }
        fn goes_on(&self, _: u64, _: &Inst) -> bool {
            true
        }
    }

    const BASE: u64 = 0x1_4000_1000;

    fn cfg_of(
        code: &[u8],
        entry: u64,
        extent: Option<Range<u64>>,
        cap: u32,
    ) -> Result<UnitCfg, Refuse> {
        form_with(
            &mut Bytes(code.to_vec()),
            &UnitPlan { entry, extent, cap },
            false,
        )
    }

    fn starts(u: &UnitCfg) -> Vec<u64> {
        u.rpo
            .iter()
            .map(|&b| u.blocks[b as usize].start - BASE)
            .collect()
    }

    // 0: cmp eax,1; 3: je 9; 5: inc ebx; 7: jmp 11; 9: dec ebx; 11: ret
    const DIAMOND: &[u8] = &[
        0x83, 0xf8, 0x01, 0x74, 0x04, 0xff, 0xc3, 0xeb, 0x02, 0xff, 0xcb, 0xc3,
    ];

    #[test]
    fn a_diamond_has_one_join() {
        let u = cfg_of(DIAMOND, BASE, None, 512).unwrap();
        assert_eq!(u.blocks.len(), 4);
        assert_eq!(
            starts(&u),
            [0, 5, 9, 11],
            "the fall-through follows its block"
        );
        assert!(u.loops.is_empty());
        assert_eq!(u.blocks[u.rpo[3] as usize].preds.len(), 2);
        let l = layout(&u);
        assert_eq!(
            l.head,
            [
                Head::Entry,
                Head::Carry,
                Head::Path,
                Head::Join { safe: false }
            ]
        );
        assert_eq!(
            l.fall,
            [Edge::Carry, Edge::Join(3), Edge::Join(3), Edge::None]
        );
        assert_eq!(l.taken[1], Some(Taken::Path(2)));
    }

    // 0: xor eax,eax; 2: add eax,ecx; 4: dec ecx; 6: jnz 2; 8: ret
    const LOOP: &[u8] = &[0x31, 0xc0, 0x01, 0xc8, 0xff, 0xc9, 0x75, 0xfa, 0xc3];

    #[test]
    fn loops_have_a_safe_head_and_one_below_the_entry_joins_it() {
        let u = cfg_of(LOOP, BASE, None, 512).unwrap();
        assert_eq!(starts(&u), [0, 2, 8]);
        let l = layout(&u);
        assert_eq!(
            l.head,
            [Head::Entry, Head::Join { safe: true }, Head::Carry]
        );
        assert_eq!(l.taken[3], Some(Taken::Join(1)));
        // entered at its counter: the loop's head lies below the entry, inside the extent
        let u = cfg_of(LOOP, BASE + 4, Some(BASE..BASE + 9), 512).unwrap();
        assert_eq!(starts(&u), [4, 8, 2]);
        assert_eq!(u.loops, [0]);
        let l = layout(&u);
        assert_eq!(
            l.head,
            [Head::Entry, Head::Carry, Head::Join { safe: true }]
        );
        assert_eq!(
            l.fall[2],
            Edge::Join(0),
            "the head below falls into the entry"
        );
        assert_eq!(
            l.taken[1],
            Some(Taken::Join(2)),
            "a backward edge's target is checked"
        );
        // with no room below the entry: the loop leaves through its slot
        let u = cfg_of(LOOP, BASE + 4, Some(BASE + 4..BASE + 9), 512).unwrap();
        assert_eq!(starts(&u), [4, 8]);
        assert!(u.loops.is_empty());
    }

    #[test]
    fn the_cap_and_the_extent_leave_through_exits() {
        let u = cfg_of(DIAMOND, BASE, None, 3).unwrap();
        assert!(u.blocks.iter().map(|b| b.insts.len()).sum::<usize>() <= 3);
        let u = cfg_of(DIAMOND, BASE, Some(BASE..BASE + 9), 512).unwrap();
        assert_eq!(
            u.blocks[0].succ[1], None,
            "the taken target past the extent"
        );
        assert_eq!(layout(&u).taken[1], Some(Taken::Exit));
    }

    #[test]
    fn single_blocks_and_bad_entries_are_refused() {
        assert_eq!(
            cfg_of(&[0x90, 0xc3], BASE, None, 512).err(),
            Some(Refuse::Single)
        );
        // FLD1
        assert_eq!(
            cfg_of(&[0xd9, 0xe8, 0xc3], BASE, None, 512).err(),
            Some(Refuse::Decode)
        );
    }

    #[test]
    fn a_target_inside_a_block_splits_it() {
        // 0: inc eax; 2: inc ebx; 4: dec ecx; 6: jnz 2; 8: ret
        let code = [0xff, 0xc0, 0xff, 0xc3, 0xff, 0xc9, 0x75, 0xfa, 0xc3];
        let u = cfg_of(&code, BASE, None, 512).unwrap();
        assert_eq!(starts(&u), [0, 2, 8]);
        assert_eq!(u.blocks[0].succ, [Some(1), None]);
        assert_eq!(u.loops, [1]);
    }

    #[test]
    fn a_small_join_is_copied_into_its_predecessors() {
        let u = tail_dup(cfg_of(DIAMOND, BASE, None, 512).unwrap(), 128);
        assert_eq!(
            starts(&u),
            [0, 5, 11, 9, 11],
            "each arm goes on into its own RET"
        );
        let l = layout(&u);
        assert_eq!(
            l.head,
            [
                Head::Entry,
                Head::Carry,
                Head::Carry,
                Head::Path,
                Head::Carry
            ]
        );
        assert!(u.blocks.iter().all(|b| b.preds.len() <= 1), "no join left");
        // (the budget: no copy past it)
        assert_eq!(
            tail_dup(cfg_of(DIAMOND, BASE, None, 512).unwrap(), 0)
                .blocks
                .len(),
            4
        );
    }

    #[test]
    fn loop_heads_and_large_joins_stay_joins() {
        let u = tail_dup(cfg_of(LOOP, BASE, None, 512).unwrap(), 128);
        assert_eq!(starts(&u), [0, 2, 8]);
        // the diamond's join holds 6 INC ECX and the RET: past TAIL_MAX
        let mut code = DIAMOND[..11].to_vec();
        code.extend([0xff, 0xc1].repeat(6));
        code.push(0xc3);
        let u = tail_dup(cfg_of(&code, BASE, None, 512).unwrap(), 128);
        assert_eq!(u.blocks.len(), 4);
        assert_eq!(layout(&u).head[3], Head::Join { safe: false });
    }

    #[test]
    fn m6a_i386_single_self_loop_and_x64_call_self_loop() {
        // 1-block self-loop without CALL: 0: add eax, edx; 2: sub ecx, 1; 5: jnz 0 (75 f9); 7: ret
        let self_loop = [0x01, 0xd0, 0x83, 0xe9, 0x01, 0x75, 0xf9, 0xc3];
        // i386 (bits32 = true) keeps the old rule: a 1-block self-loop STILL forms a unit!
        let u32 = form_with(
            &mut Bytes(self_loop.to_vec()),
            &UnitPlan {
                entry: BASE,
                extent: None,
                cap: 512,
            },
            true,
        );
        assert!(
            u32.is_ok(),
            "i386 1-block self-loop must form a unit: {:?}",
            u32.err()
        );
        // x64 (bits32 = false) refuses a call-free 1-block self-loop (LOOPSTEADY wins).
        let u64_nocall = form_with(
            &mut Bytes(self_loop.to_vec()),
            &UnitPlan {
                entry: BASE,
                extent: None,
                cap: 512,
            },
            false,
        );
        assert_eq!(u64_nocall.err(), Some(Refuse::Single));
        // x64 (bits32 = false) 1-block self-loop WITH a CALL still forms so CALLINL-U applies:
        // 0: call +0x100 (e8 00 01 00 00); 5: sub ecx, 1; 8: jnz 0 (75 f6); 10: ret
        let call_loop = [
            0xe8, 0x00, 0x01, 0x00, 0x00, 0x83, 0xe9, 0x01, 0x75, 0xf6, 0xc3,
        ];
        let u64_call = form_with(
            &mut Bytes(call_loop.to_vec()),
            &UnitPlan {
                entry: BASE,
                extent: None,
                cap: 512,
            },
            false,
        );
        assert!(
            u64_call.is_ok(),
            "x64 1-block self-loop with CALL must form a unit: {:?}",
            u64_call.err()
        );
    }
}
