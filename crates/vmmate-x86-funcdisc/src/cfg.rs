//! The CFG builder: recursive descent from one entry, with deferred jump-table resolution,
//! tail-call and no-return classification, and conflict detection.
//!
//! Instructions are decoded once each into an address-ordered map. A branch into the middle of
//! a decoded instruction, an instruction that overlaps another, undecodable bytes or a path that
//! leaves executable memory stops the walk with [`Status::Conflict`]: the caller marks the
//! function unknown instead of guessing which decoding is real.

use std::collections::{BTreeMap, BTreeSet};

use crate::decode::{Flow, Insn, Mode, Rm, decode};
use crate::slice::{self, Step};
use crate::{FastMap as HashMap, FastSet, Memory};

/// What the builder may ask about the rest of the image.
pub trait Knowledge {
    /// A known function entry (a jump there is a tail call, falling into it ends the function).
    fn is_start(&self, va: u64) -> bool;
    /// A call to this address never returns.
    fn noreturn(&self, va: u64) -> bool;
    /// A call or jump through this memory slot (an import slot) never returns.
    fn noreturn_slot(&self, slot: u64) -> bool;
    /// An import address table slot.
    fn is_import_slot(&self, slot: u64) -> bool;
    /// Code that unwind info assigns to some function: a function without unwind bounds that
    /// reaches it has left its own code (a tail call or a fall into the next function).
    fn claimed(&self, va: u64) -> bool;
}

/// A knowledge base that knows nothing (region discovery).
pub struct Nothing;

impl Knowledge for Nothing {
    fn is_start(&self, _: u64) -> bool {
        false
    }
    fn noreturn(&self, _: u64) -> bool {
        false
    }
    fn noreturn_slot(&self, _: u64) -> bool {
        false
    }
    fn is_import_slot(&self, _: u64) -> bool {
        false
    }
    fn claimed(&self, _: u64) -> bool {
        false
    }
}

/// Where a call or tail call goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Direct(u64),
    /// Through a memory slot at a constant address (an import slot or a function pointer).
    Slot(u64),
    /// Through a register or a computed address.
    Indirect,
}

/// How a block ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Term {
    /// Falls into the next block (which starts a branch target).
    Fall,
    /// Direct jump within the function.
    Jump,
    /// Conditional branch: successors are the taken target and the fall-through.
    Branch,
    /// Resolved jump table.
    Table,
    /// Unresolved indirect jump: successors unknown.
    Indirect,
    Ret,
    /// INT3, HLT, UD2, __fastfail, far transfers: the path ends.
    Stop,
    /// A jump (or conditional jump) to another function or an import.
    TailCall,
    /// A call that does not return.
    NoReturnCall,
    /// Falls into another function's entry or out of the function's unwind range.
    FallOut,
    /// The walk stopped on a conflict or a limit inside this block.
    Broken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub start: u64,
    /// Exclusive end (the byte after the last instruction).
    pub end: u64,
    pub insns: u32,
    pub term: Term,
    /// Intra-function successors.
    pub succs: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    pub at: u64,
    pub target: Target,
    pub noreturn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpTable {
    /// The indirect jump.
    pub at: u64,
    pub table: u64,
    pub entry_size: u8,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Complete,
    /// Some indirect jump has unknown successors.
    Incomplete,
    /// Decoding conflicted at this address (see the module docs).
    Conflict {
        at: u64,
        why: &'static str,
    },
    /// The instruction limit was reached.
    Truncated,
}

/// A recovered control-flow graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cfg {
    pub entry: u64,
    /// Blocks in address order; the entry block is the one starting at `entry`.
    pub blocks: Vec<Block>,
    pub calls: Vec<Call>,
    /// Tail-call and fall-out destinations (other functions or imports).
    pub tail_calls: Vec<Target>,
    pub tables: Vec<JumpTable>,
    /// Executable addresses taken by RIP-relative or absolute operands (code-pointer hints).
    pub refs: Vec<u64>,
    pub status: Status,
    pub insns: u32,
    /// Every decoded instruction's address, ascending (instruction boundaries).
    pub insn_starts: Vec<u64>,
}

impl Cfg {
    /// Whether some path reaches a return or leaves through a tail call or fall-out.
    pub fn may_return(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b.term, Term::Ret | Term::Indirect | Term::Broken))
            || !matches!(self.status, Status::Complete)
    }

    /// The block holding `va` (at an instruction or inside one).
    pub fn block_at(&self, va: u64) -> Option<&Block> {
        let i = self.blocks.partition_point(|b| b.start <= va);
        let mut j = i;
        while j > 0 {
            j -= 1;
            let b = &self.blocks[j];
            if va < b.end {
                return Some(b);
            }
            if i - j > 4 {
                break;
            }
        }
        None
    }

    /// Byte ranges covered by the blocks, merged.
    pub fn ranges(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for b in &self.blocks {
            match out.last_mut() {
                Some(l) if b.start <= l.1 => l.1 = l.1.max(b.end),
                _ => out.push((b.start, b.end)),
            }
        }
        out
    }
}

/// Builder limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_insns: usize,
    /// Without unwind bounds, treat a jump to an address below the entry as a tail call.
    pub tail_before_entry: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_insns: 200_000,
            tail_before_entry: true,
        }
    }
}

/// A branch edge that leaves the function.
const NONE: u64 = u64::MAX;

/// What ends the walk at an instruction (terminators only).
#[derive(Clone, Debug)]
enum End {
    Jump(u64),
    Branch(u64, u64),
    Table(Vec<u64>),
    Indirect,
    Ret,
    Stop,
    TailCall,
    NoReturnCall,
    FallOut,
    Broken,
}

struct Builder<'a> {
    mem: &'a dyn Memory,
    mode: Mode,
    k: &'a dyn Knowledge,
    bounds: Option<&'a [(u64, u64)]>,
    limits: Limits,
    tail_before_entry: bool,
    entry: u64,
    insns: BTreeMap<u64, Insn>,
    ends: HashMap<u64, End>,
    leaders: BTreeSet<u64>,
    /// Intra-function branch sources per target.
    preds: HashMap<u64, Vec<u64>>,
    work: Vec<u64>,
    deferred: Vec<u64>,
    calls: Vec<Call>,
    tails: Vec<Target>,
    tables: Vec<JumpTable>,
    refs: Vec<u64>,
    status: Status,
    /// Jump-table entries resolved so far: charged to \`max_insns\` with the instructions.
    table_entries: usize,
}

/// Build the CFG of the function at `entry`. `bounds` (from unwind info) limits the
/// function's bytes: a jump outside them is a tail call.
pub fn build(
    mem: &dyn Memory,
    mode: Mode,
    k: &dyn Knowledge,
    entry: u64,
    bounds: Option<&[(u64, u64)]>,
    limits: Limits,
) -> Cfg {
    let mut b = Builder {
        mem,
        mode,
        k,
        bounds,
        limits,
        tail_before_entry: limits.tail_before_entry,
        entry,
        insns: BTreeMap::new(),
        ends: HashMap::default(),
        leaders: BTreeSet::from([entry]),
        preds: HashMap::default(),
        work: vec![entry],
        deferred: Vec::new(),
        calls: Vec::new(),
        tails: Vec::new(),
        tables: Vec::new(),
        refs: Vec::new(),
        status: Status::Complete,
        table_entries: 0,
    };
    loop {
        while let Some(a) = b.work.pop() {
            b.walk(a);
            if !matches!(b.status, Status::Complete | Status::Incomplete) {
                break;
            }
        }
        if !matches!(b.status, Status::Complete | Status::Incomplete) || b.deferred.is_empty() {
            break;
        }
        for j in std::mem::take(&mut b.deferred) {
            if !matches!(b.status, Status::Complete | Status::Incomplete) {
                break;
            }
            b.resolve_table(j);
        }
    }
    b.finish()
}

impl Builder<'_> {
    /// Whether `va` belongs to this function's own code region.
    fn in_bounds(&self, va: u64) -> bool {
        match self.bounds {
            // ascending and disjoint (Kb::bounds merges them)
            Some(r) => {
                let i = r.partition_point(|&(s, _)| s <= va);
                i > 0 && va < r[i - 1].1
            }
            None => !self.k.claimed(va),
        }
    }

    fn conflict(&mut self, at: u64, why: &'static str) {
        if !matches!(self.status, Status::Conflict { .. }) {
            self.status = Status::Conflict { at, why };
        }
    }

    /// The instruction holding `va` strictly inside it.
    fn inside(&self, va: u64) -> bool {
        self.insns
            .range(..va)
            .next_back()
            .is_some_and(|(&s, i)| s + i.len as u64 > va)
    }

    /// Whether control reaching `va` leaves this function: another function's entry, outside
    /// the unwind bounds, or (with no bounds) before this function's entry, where only another
    /// function can be (compilers place a function's entry block first, cold parts aside).
    fn leaves(&self, va: u64) -> bool {
        va != self.entry
            && (self.k.is_start(va)
                || !self.in_bounds(va)
                || (self.bounds.is_none() && self.tail_before_entry && va < self.entry))
    }

    /// Classify a direct branch target: `Some(t)` when it stays in the function.
    fn branch(&mut self, from: u64, t: u64) -> Option<u64> {
        if self.leaves(t) {
            self.tails.push(Target::Direct(t));
            return None;
        }
        if !self.mem.is_exec(t) {
            self.conflict(t, "branch out of executable memory");
            return None;
        }
        if self.inside(t) {
            self.conflict(t, "branch into an instruction");
            return None;
        }
        self.preds.entry(t).or_default().push(from);
        if self.leaders.insert(t) {
            self.work.push(t);
        }
        Some(t)
    }

    fn walk(&mut self, mut a: u64) {
        let mut zeros = 0;
        loop {
            if self.insns.contains_key(&a) {
                return;
            }
            if self.insns.len() + self.table_entries >= self.limits.max_insns {
                self.status = Status::Truncated;
                return;
            }
            if self.inside(a) {
                self.conflict(a, "instructions overlap");
                return;
            }
            let mut buf = [0u8; 15];
            let n = self.mem.read(a, &mut buf);
            let ins = match decode(self.mode, &buf[..n], a) {
                Ok(i) => i,
                Err(_) => {
                    self.conflict(a, "undecodable bytes");
                    return;
                }
            };
            let next = a + ins.len as u64;
            // zero fill (an unreadable page the caller zeroed, or padding) decodes as
            // "add [rax], al" runs that no compiler emits twice in a row
            zeros = if buf[..2] == [0, 0] { zeros + 1 } else { 0 };
            if zeros >= 2 {
                self.conflict(a, "zero-filled bytes");
                return;
            }
            if !self.mem.is_exec(next - 1) {
                self.conflict(a, "instruction leaves executable memory");
                return;
            }
            if self.insns.range(a + 1..next).next().is_some() {
                self.conflict(a, "instructions overlap");
                return;
            }
            self.insns.insert(a, ins);
            if let Some(t) = ins.target
                && !matches!(ins.flow, Flow::Jmp | Flow::Jcc | Flow::Call)
                && self.mem.is_exec(t)
            {
                self.refs.push(t);
            }
            let end = match ins.flow {
                Flow::Seq | Flow::Sys => None,
                Flow::Ret => Some(End::Ret),
                Flow::Stop => Some(End::Stop),
                Flow::Jmp => {
                    let t = ins.target.unwrap_or(0);
                    if self.bounds.is_none()
                        && self.tail_before_entry
                        && self.jumps_over_padding(next, t)
                    {
                        self.tails.push(Target::Direct(t));
                        self.ends.insert(a, End::TailCall);
                        return;
                    }
                    Some(match self.branch(a, t) {
                        Some(t) => End::Jump(t),
                        None if matches!(self.status, Status::Conflict { .. }) => End::Broken,
                        None => End::TailCall,
                    })
                }
                Flow::Jcc => {
                    let t = ins.target.unwrap_or(0);
                    let taken = self.branch(a, t);
                    if matches!(self.status, Status::Conflict { .. }) {
                        Some(End::Broken)
                    } else {
                        // either edge may leave the function (a conditional tail call, or a
                        // fall into the next function): NONE marks such an edge
                        let fall = if self.leaves(next) {
                            self.tails.push(Target::Direct(next));
                            NONE
                        } else {
                            if self.leaders.insert(next) {
                                self.work.push(next);
                            }
                            next
                        };
                        Some(End::Branch(taken.unwrap_or(NONE), fall))
                    }
                }
                Flow::Call => {
                    let t = ins.target.unwrap_or(0);
                    let noret = self.k.noreturn(t);
                    if t != next {
                        self.calls.push(Call {
                            at: a,
                            target: Target::Direct(t),
                            noreturn: noret,
                        });
                    }
                    noret.then_some(End::NoReturnCall)
                }
                Flow::CallInd => {
                    let target = self.slot(&ins).map_or(Target::Indirect, Target::Slot);
                    let noret = matches!(target, Target::Slot(s) if self.k.noreturn_slot(s));
                    self.calls.push(Call {
                        at: a,
                        target,
                        noreturn: noret,
                    });
                    noret.then_some(End::NoReturnCall)
                }
                Flow::JmpInd => match self.slot(&ins) {
                    Some(s) if self.k.is_import_slot(s) => {
                        self.tails.push(Target::Slot(s));
                        Some(End::TailCall)
                    }
                    _ => {
                        self.deferred.push(a);
                        Some(End::Indirect)
                    }
                },
            };
            if let Some(e) = end {
                self.ends.insert(a, e);
                return;
            }
            // fall through: into another function, out of the unwind range, or on. Falling into
            // padding (NOP or INT3) after the range ends names no function: it follows a call
            // that never returns (GCC 16 keeps one NOP after such a call inside the range).
            if self.leaves(next) {
                self.ends.insert(a, End::FallOut);
                if !self.padding_at(next) {
                    self.tails.push(Target::Direct(next));
                }
                return;
            }
            a = next;
        }
    }

    /// A forward jump to a 16-byte aligned address over nothing but padding (NOPs, INT3): the
    /// code after a function's last jump is padding, so the target starts another function.
    fn jumps_over_padding(&self, from: u64, t: u64) -> bool {
        if t <= from || !t.is_multiple_of(16) || t - from > 16 || self.insns.contains_key(&t) {
            return false;
        }
        let mut a = from;
        while a < t {
            let mut buf = [0u8; 15];
            let n = self.mem.read(a, &mut buf);
            match decode(self.mode, &buf[..n], a) {
                Ok(i) if i.op == crate::decode::Op::Nop || buf[0] == 0xcc => a += i.len as u64,
                _ => return false,
            }
        }
        a == t
    }

    /// Whether the instruction at `va` is padding (a NOP or INT3).
    fn padding_at(&self, va: u64) -> bool {
        let mut buf = [0u8; 15];
        let n = self.mem.read(va, &mut buf);
        n > 0
            && (buf[0] == 0xcc
                || decode(self.mode, &buf[..n], va).is_ok_and(|i| i.op == crate::decode::Op::Nop))
    }

    /// The constant slot address of an indirect call or jump through memory.
    fn slot(&self, ins: &Insn) -> Option<u64> {
        match ins.rm {
            Rm::Mem(m) if m.index.is_none() && !m.seg_fs_gs => match (m.base, self.mode) {
                (Some(crate::decode::RIP), _) => ins.target,
                (None, Mode::X86) => Some(m.disp as u64),
                _ => None,
            },
            _ => None,
        }
    }

    fn leave_at(&self, va: u64) -> bool {
        let mut b = [0u8; 1];
        self.mem.read(va, &mut b) == 1 && b[0] == 0xc9
    }

    /// The unique-predecessor trace ending at the indirect jump `j` (oldest first).
    fn trace(&self, j: u64) -> Vec<Step> {
        let mut out = vec![Step {
            va: j,
            ins: self.insns[&j],
            taken: None,
        }];
        let mut cur = j;
        while out.len() < 64 {
            let prev = self
                .insns
                .range(..cur)
                .next_back()
                .filter(|(s, i)| *s + i.len as u64 == cur)
                .filter(|(s, _)| match self.ends.get(s) {
                    None => true,
                    Some(End::Branch(_, f)) => *f == cur,
                    _ => false,
                })
                .map(|(s, i)| (*s, *i));
            let branches = self.preds.get(&cur).map_or(&[][..], |v| v.as_slice());
            let (src, taken) = match (prev, branches) {
                (Some((s, _)), []) => (s, false),
                (None, [s]) => (*s, true),
                _ => break,
            };
            let ins = self.insns[&src];
            out.push(Step {
                va: src,
                ins,
                taken: (ins.flow == Flow::Jcc).then_some(taken),
            });
            cur = src;
        }
        out.reverse();
        out
    }

    fn resolve_table(&mut self, j: u64) {
        let tr = self.trace(j);
        let Some(t) = slice::resolve(&tr, self.mode, self.mem) else {
            // right after an epilogue (stack released by POP, ADD RSP or LEAVE) an indirect
            // jump leaves the frame: an indirect tail call, not a switch
            let epilogue = tr.len() >= 2 && {
                let p = tr[tr.len() - 2].ins;
                p.op == crate::decode::Op::Pop
                    || (p.op == crate::decode::Op::AluRmImm(crate::decode::Alu::Add)
                        && p.rm == Rm::Reg(crate::decode::RSP))
                    || self.leave_at(tr[tr.len() - 2].va)
            };
            if epilogue {
                self.tails.push(Target::Indirect);
                self.ends.insert(j, End::TailCall);
                return;
            }
            if self.status == Status::Complete {
                self.status = Status::Incomplete;
            }
            return;
        };
        // every entry costs a successor check, so entries count against the walk's limit
        self.table_entries += t.targets.len();
        if self.insns.len() + self.table_entries >= self.limits.max_insns {
            self.status = Status::Truncated;
            return;
        }
        let mut seen = FastSet::default();
        let mut succs = Vec::new();
        for &target in &t.targets {
            if seen.insert(target)
                && let Some(s) = self.branch(j, target)
            {
                succs.push(s);
            }
        }
        self.tables.push(JumpTable {
            at: j,
            table: t.table,
            entry_size: t.entry_size,
            count: t.count,
        });
        self.ends.insert(j, End::Table(succs));
    }

    fn finish(mut self) -> Cfg {
        let mut blocks: Vec<Block> = Vec::new();
        let mut cur: Option<Block> = None;
        let mut expect = 0u64;
        for (&a, ins) in &self.insns {
            if let Some(b) = cur.take() {
                if a == expect && !self.leaders.contains(&a) {
                    cur = Some(b);
                } else {
                    let mut b = b;
                    if a == expect {
                        b.term = Term::Fall;
                        b.succs = vec![a];
                    }
                    blocks.push(b);
                }
            }
            let b = cur.get_or_insert(Block {
                start: a,
                end: a,
                insns: 0,
                term: Term::Broken,
                succs: Vec::new(),
            });
            b.end = a + ins.len as u64;
            b.insns += 1;
            expect = b.end;
            if let Some(e) = self.ends.remove(&a) {
                let (term, succs) = match e {
                    End::Jump(t) => (Term::Jump, vec![t]),
                    End::Branch(t, f) => (
                        Term::Branch,
                        [t, f].into_iter().filter(|&x| x != NONE).collect(),
                    ),
                    End::Table(s) => (Term::Table, s),
                    End::Indirect => (Term::Indirect, Vec::new()),
                    End::Ret => (Term::Ret, Vec::new()),
                    End::Stop => (Term::Stop, Vec::new()),
                    End::TailCall => (Term::TailCall, Vec::new()),
                    End::NoReturnCall => (Term::NoReturnCall, Vec::new()),
                    End::FallOut => (Term::FallOut, Vec::new()),
                    End::Broken => (Term::Broken, Vec::new()),
                };
                if let Some(mut b) = cur.take() {
                    b.term = term;
                    b.succs = succs;
                    blocks.push(b);
                }
            }
        }
        if let Some(b) = cur {
            blocks.push(b);
        }
        let insns = self.insns.len() as u32;
        let insn_starts = self.insns.keys().copied().collect();
        let mut refs = self.refs;
        refs.sort_unstable();
        refs.dedup();
        Cfg {
            entry: self.entry,
            blocks,
            calls: self.calls,
            tail_calls: self.tails,
            tables: self.tables,
            refs,
            status: self.status,
            insns,
            insn_starts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lazy::discover_region;

    struct Flat(Vec<u8>);
    impl Memory for Flat {
        fn read(&self, va: u64, buf: &mut [u8]) -> usize {
            let Some(off) = va.checked_sub(0x1000).map(|o| o as usize) else {
                return 0;
            };
            if off >= self.0.len() {
                return 0;
            }
            let n = buf.len().min(self.0.len() - off);
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            n
        }
        fn is_exec(&self, va: u64) -> bool {
            va >= 0x1000 && va < 0x1000 + self.0.len() as u64
        }
    }

    #[test]
    fn loop_blocks() {
        // xor eax,eax ; L: inc eax ; cmp eax,10 ; jne L ; ret
        let m = Flat(vec![
            0x31, 0xc0, 0xff, 0xc0, 0x83, 0xf8, 0x0a, 0x75, 0xf9, 0xc3,
        ]);
        let c = discover_region(&m, Mode::X64, 0x1000, 100);
        assert_eq!(c.status, Status::Complete);
        let shape: Vec<(u64, u64, Term, Vec<u64>)> = c
            .blocks
            .iter()
            .map(|b| (b.start, b.end, b.term, b.succs.clone()))
            .collect();
        assert_eq!(
            shape,
            vec![
                (0x1000, 0x1002, Term::Fall, vec![0x1002]),
                (0x1002, 0x1009, Term::Branch, vec![0x1002, 0x1009]),
                (0x1009, 0x100a, Term::Ret, vec![]),
            ]
        );
        assert!(!c.may_return() || c.blocks.iter().any(|b| b.term == Term::Ret));
    }

    #[test]
    fn overlap_is_a_conflict_not_a_guess() {
        // jz +1 lands inside the CALL that the fall-through decodes
        let m = Flat(vec![0x74, 0x01, 0xe8, 0xc3, 0x00, 0x00, 0x00, 0xc3]);
        let c = discover_region(&m, Mode::X64, 0x1000, 100);
        assert!(
            matches!(c.status, Status::Conflict { .. }),
            "{:?}",
            c.status
        );
        // undecodable bytes on a path, too
        let m = Flat(vec![0x90, 0x06, 0xc3]);
        let c = discover_region(&m, Mode::X64, 0x1000, 100);
        assert!(matches!(
            c.status,
            Status::Conflict {
                why: "undecodable bytes",
                ..
            }
        ));
        // zero fill
        let m = Flat(vec![0x90, 0, 0, 0, 0, 0xc3]);
        let c = discover_region(&m, Mode::X64, 0x1000, 100);
        assert!(matches!(
            c.status,
            Status::Conflict {
                why: "zero-filled bytes",
                ..
            }
        ));
        // a walk that leaves executable memory
        let m = Flat(vec![0xe9, 0x00, 0x10, 0x00, 0x00]);
        let c = discover_region(&m, Mode::X64, 0x1000, 100);
        assert!(matches!(c.status, Status::Conflict { .. }));
    }

    /// K blocks of \`cmp eax, 4095 ; ja next ; jmp [eax*4 + T]\` share one 4096-entry table of
    /// distinct \`ret\`s: the entries count against \`max_insns\`, so the walk stops after about
    /// max_insns / 4096 tables instead of resolving K x 4096 edges.
    #[test]
    fn switch_chain_sharing_one_table_is_bounded() {
        const K: u64 = 10_000;
        const BLOCK: u64 = 15;
        let rets = 0x1000 + K * BLOCK;
        let table = rets + 4096;
        let mut code = Vec::new();
        for _ in 0..K {
            code.extend_from_slice(&[0x81, 0xf8, 0xff, 0x0f, 0, 0, 0x77, 0x07, 0xff, 0x24, 0x85]);
            code.extend_from_slice(&(table as u32).to_le_bytes());
        }
        code.extend(std::iter::repeat_n(0xc3, 4096));
        for i in 0..4096 {
            code.extend_from_slice(&(rets as u32 + i).to_le_bytes());
        }
        let c = discover_region(&Flat(code), Mode::X86, 0x1000, 200_000);
        assert_eq!(c.status, Status::Truncated);
        assert!(!c.tables.is_empty());
        assert!(
            c.tables.len() as u64 <= 200_000 / 4096,
            "{} tables",
            c.tables.len()
        );
        let edges: usize = c.blocks.iter().map(|b| b.succs.len()).sum();
        assert!(edges <= 200_000 + 2 * K as usize, "{edges} edges");
    }

    #[test]
    fn limits_truncate() {
        let m = Flat(vec![0x90; 64]);
        let c = discover_region(&m, Mode::X86, 0x1000, 8);
        assert_eq!(c.status, Status::Truncated);
        assert_eq!(c.insns, 8);
    }
}
