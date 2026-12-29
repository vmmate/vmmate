//! Jump-table recovery: a backward slice from an indirect jump to a table load and to the bounds
//! check that limits its index.
//!
//! The slice evaluates the jump's register (or memory operand) symbolically over a trace of the
//! instructions that reach it (a unique-predecessor chain, built by [`crate::cfg`]):
//!
//! - absolute tables: `jmp [T + idx*4]` (i386), `mov r, [T + idx*8]; jmp r`;
//! - relative tables: `lea b, [rip+T]; movsxd r, [b + idx*4]; add r, b; jmp r` (GCC, Clang),
//!   and image-relative ones: `mov r32, [IB + idx*4 + T]; add r, IB; jmp r` (MSVC);
//! - two-level tables: the index is itself a byte (or word) loaded from a second table.
//!
//! The index must be bounded by an unsigned compare against a constant on every path in the trace
//! (`cmp idx, n; ja default`, or `and idx, mask`), followed through register copies, zero and
//! sign extension and stack slots. Without that bound, or when any entry is not executable code,
//! the table is refused: no entry count is ever guessed.

use std::cell::Cell;

use crate::Memory;
use crate::decode::{Alu, Flow, Insn, Mode, Op, RBP, RIP, RSP, Rm, writes};

/// Entries read from one table at most.
pub const MAX_ENTRIES: u64 = 4096;
const MAX_DEPTH: u32 = 32;
/// Register evaluations per resolve: an `add r, r` evaluates its register twice, so depth alone
/// lets a chain of them cost 2^MAX_DEPTH.
const MAX_EVALS: u32 = 4096;

/// One instruction of a trace: `taken` says which edge of a Jcc the path followed.
#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub va: u64,
    pub ins: Insn,
    pub taken: Option<bool>,
}

/// A recovered table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub table: u64,
    pub entry_size: u8,
    /// Entry count (bound + 1).
    pub count: u32,
    /// Targets in entry order (duplicates kept).
    pub targets: Vec<u64>,
}

#[derive(Clone, Debug)]
enum Root {
    /// The value of `reg` just before trace step `at`.
    Reg { reg: u8, at: usize },
    /// A byte or word loaded from a second, index-bounded table.
    Table(Box<Load>),
}

#[derive(Clone, Debug)]
struct Load {
    table: u64,
    var: Root,
    scale: u8,
    width: u8,
    signed: bool,
    plus: u64,
}

#[derive(Clone, Debug)]
enum Val {
    Const(u64),
    /// `k + var * scale`
    Lin {
        k: u64,
        var: Root,
        scale: u8,
    },
    /// `plus + extend(mem[table + var * scale])`
    Load(Load),
}

fn var(reg: u8, at: usize) -> Val {
    Val::Lin {
        k: 0,
        var: Root::Reg { reg, at },
        scale: 1,
    }
}

struct Slicer<'t> {
    t: &'t [Step],
    mode: Mode,
    mem: &'t dyn Memory,
    evals: Cell<u32>,
}

/// Resolve the indirect jump that ends `trace` (oldest step first) to a bounded table.
pub fn resolve(trace: &[Step], mode: Mode, mem: &dyn Memory) -> Option<Table> {
    let last = trace.len().checked_sub(1)?;
    let jmp = trace[last].ins;
    if jmp.flow != Flow::JmpInd {
        return None;
    }
    let s = Slicer {
        t: trace,
        mode,
        mem,
        evals: Cell::new(MAX_EVALS),
    };
    let ptr = s.ptr_size();
    let v = match jmp.rm {
        Rm::Reg(r) => s.eval(r, last, 0)?,
        Rm::Mem(m) => s.load(&m, last, ptr, false, 0)?,
        Rm::None => return None,
    };
    let Val::Load(l) = v else {
        return None;
    };
    let absolute = l.plus == 0 && !l.signed && l.width == ptr;
    let relative = l.width == 4 && l.plus != 0;
    if !(absolute || relative) || l.scale != l.width {
        return None;
    }
    let n = s.bound(&l.var, 0)?;
    if n >= MAX_ENTRIES {
        return None;
    }
    let mut targets = Vec::with_capacity(n as usize + 1);
    for i in 0..=n {
        let e = s.read(l.table.wrapping_add(i * l.scale as u64), l.width)?;
        let t = if absolute {
            e
        } else if l.signed {
            l.plus.wrapping_add(e as u32 as i32 as i64 as u64)
        } else {
            l.plus.wrapping_add(e)
        };
        let t = s.wrap(t);
        if !mem.is_exec(t) {
            return None;
        }
        targets.push(t);
    }
    Some(Table {
        table: l.table,
        entry_size: l.width,
        count: n as u32 + 1,
        targets,
    })
}

impl Slicer<'_> {
    fn ptr_size(&self) -> u8 {
        if self.mode == Mode::X64 { 8 } else { 4 }
    }

    fn wrap(&self, v: u64) -> u64 {
        if self.mode == Mode::X64 {
            v
        } else {
            v & 0xffff_ffff
        }
    }

    fn read(&self, va: u64, width: u8) -> Option<u64> {
        let mut b = [0u8; 8];
        let w = width as usize;
        (self.mem.read(va, &mut b[..w]) == w).then(|| u64::from_le_bytes(b))
    }

    /// The value of `reg` just before step `i`.
    fn eval(&self, reg: u8, i: usize, d: u32) -> Option<Val> {
        let left = self.evals.get();
        if d > MAX_DEPTH || left == 0 {
            return None;
        }
        self.evals.set(left - 1);
        for j in (0..i).rev() {
            if writes(&self.t[j].ins) & (1 << reg) != 0 {
                return Some(self.def(reg, j, i, d + 1));
            }
        }
        Some(var(reg, i))
    }

    /// The value step `j` leaves in `reg` (which it writes), used at step `i`. A value it
    /// cannot express is a variable rooted at the use, so the bound walk starts there and sees
    /// every check between the definition and the use.
    fn def(&self, reg: u8, j: usize, i: usize, d: u32) -> Val {
        let ins = self.t[j].ins;
        let after = var(reg, i);
        let full = ins.opsize >= 4;
        let v = match ins.op {
            Op::MovImm if ins.rm == Rm::Reg(reg) && full => {
                Some(Val::Const(self.mask(ins.imm as u64, ins.opsize)))
            }
            Op::Lea if ins.reg == reg && full => match ins.rm {
                Rm::Mem(m) => self.addr(&m, j, d).map(|v| self.mask_val(v, ins.opsize)),
                _ => None,
            },
            Op::Mov if ins.reg == reg && full => match ins.rm {
                // a narrowing copy keeps its own root, so the bound walk sees the width change
                Rm::Reg(s) => match self.eval(s, j, d) {
                    Some(Val::Const(c)) => Some(Val::Const(self.mask(c, ins.opsize))),
                    v if ins.opsize == self.ptr_size() => v,
                    _ => None,
                },
                Rm::Mem(m) => self.load(&m, j, ins.opsize, false, d),
                Rm::None => None,
            },
            Op::Movsxd if ins.reg == reg => match ins.rm {
                Rm::Mem(m) => self.load(&m, j, 4, true, d),
                _ => None,
            },
            Op::Movzx if ins.reg == reg => match ins.rm {
                Rm::Mem(m) => self.load(&m, j, ins.opsize, false, d),
                _ => None,
            },
            Op::Cdqe if reg == 0 && ins.opsize == 8 => match self.eval(0, j, d) {
                Some(Val::Load(mut l)) if l.width == 4 && l.plus == 0 => {
                    l.signed = true;
                    Some(Val::Load(l))
                }
                Some(Val::Const(c)) => Some(Val::Const(c as u32 as i32 as i64 as u64)),
                _ => None,
            },
            Op::AluRegRm(Alu::Add) if ins.reg == reg && full => match ins.rm {
                Rm::Reg(s) => add(self.eval(reg, j, d), self.eval(s, j, d)),
                _ => None,
            },
            Op::AluRmReg(Alu::Add) if ins.rm == Rm::Reg(reg) && full => {
                add(self.eval(reg, j, d), self.eval(ins.reg, j, d))
            }
            Op::AluRmImm(a @ (Alu::Add | Alu::Sub)) if ins.rm == Rm::Reg(reg) && full => {
                let c = if a == Alu::Add {
                    ins.imm
                } else {
                    ins.imm.wrapping_neg()
                } as u64;
                match self.eval(reg, j, d) {
                    Some(Val::Const(x)) => Some(Val::Const(x.wrapping_add(c))),
                    Some(Val::Load(mut l)) => {
                        l.plus = l.plus.wrapping_add(c);
                        Some(Val::Load(l))
                    }
                    _ => None,
                }
            }
            Op::Shift
                if ins.rm == Rm::Reg(reg) && ins.reg & 7 == 4 && (1..=3).contains(&ins.imm) =>
            {
                scale(self.eval(reg, j, d), 1 << ins.imm)
            }
            _ => None,
        };
        v.map(|v| self.wrap_val(v)).unwrap_or(after)
    }

    fn mask(&self, v: u64, opsize: u8) -> u64 {
        if opsize == 4 { v & 0xffff_ffff } else { v }
    }

    fn mask_val(&self, v: Val, opsize: u8) -> Val {
        match v {
            Val::Const(c) => Val::Const(self.mask(c, opsize)),
            v => v,
        }
    }

    fn wrap_val(&self, v: Val) -> Val {
        match v {
            Val::Const(c) => Val::Const(self.wrap(c)),
            v => v,
        }
    }

    /// The address a memory operand of step `j` computes.
    fn addr(&self, m: &crate::decode::Mem, j: usize, d: u32) -> Option<Val> {
        if m.seg_fs_gs {
            return None;
        }
        if m.base == Some(RIP) {
            return self.t[j].ins.target.map(Val::Const);
        }
        if m.base == Some(0xff) {
            return None;
        }
        let mut v = Some(Val::Const(self.wrap(m.disp as u64)));
        if let Some(b) = m.base {
            v = add(self.eval(b, j, d), v);
        }
        if let Some(x) = m.index {
            v = add(v, scale(self.eval(x, j, d), m.scale));
        }
        v.map(|v| self.wrap_val(v))
    }

    /// A table load: the address must be a constant base plus a scaled index.
    fn load(
        &self,
        m: &crate::decode::Mem,
        j: usize,
        width: u8,
        signed: bool,
        d: u32,
    ) -> Option<Val> {
        match self.addr(m, j, d)? {
            Val::Lin { k, var, scale } if k != 0 => {
                if let Root::Reg { reg: RSP | RBP, .. } = var {
                    return None;
                }
                Some(Val::Load(Load {
                    table: k,
                    var,
                    scale,
                    width,
                    signed,
                    plus: 0,
                }))
            }
            _ => None,
        }
    }

    /// The largest value `root` can hold on the trace (inclusive).
    fn bound(&self, root: &Root, d: u32) -> Option<u64> {
        if d > 2 {
            return None;
        }
        match root {
            Root::Table(l) => {
                if l.plus != 0 || l.signed || l.width > 2 || l.scale != l.width {
                    return None;
                }
                let n = self.bound(&l.var, d + 1)?;
                if n >= MAX_ENTRIES {
                    return None;
                }
                let mut max = 0;
                for i in 0..=n {
                    max = max.max(self.read(l.table.wrapping_add(i * l.scale as u64), l.width)?);
                }
                Some(max)
            }
            Root::Reg { reg, at } => self.bound_reg(*reg, *at),
        }
    }

    /// Walk back from step `at` following copies of the index (registers and stack slots) to
    /// an unsigned bounds check (or a mask) that holds on the path the trace took.
    fn bound_reg(&self, reg: u8, at: usize) -> Option<u64> {
        let x64 = self.mode == Mode::X64;
        let mut regs: u32 = 1 << reg;
        let mut slots: Vec<(u8, i64)> = Vec::new();
        // bytes of the value the table index uses that a check must cover
        let mut need: u8 = self.ptr_size();
        let mut guard: Option<(u8, bool)> = None;
        // a 32-bit check of a 64-bit index: it holds once a 32-bit write (which zeroes the upper
        // half) is found further back
        let mut pending: Option<u64> = None;
        let slot_of = |rm: Rm| match rm {
            Rm::Mem(m)
                if m.index.is_none() && matches!(m.base, Some(RSP | RBP)) && !m.seg_fs_gs =>
            {
                Some((m.base.unwrap_or(RBP), m.disp))
            }
            _ => None,
        };
        let eff = |opsize: u8| if x64 && opsize == 4 { 8 } else { opsize };
        for j in (0..at).rev() {
            let Step { ins, taken, .. } = self.t[j];
            if ins.flow == Flow::Jcc {
                guard = taken.map(|t| (ins.cc, t));
                continue;
            }
            let is_alias = |rm: Rm, slots: &[(u8, i64)]| match rm {
                Rm::Reg(r) => regs & (1 << r) != 0,
                rm => slot_of(rm).is_some_and(|s| slots.contains(&s)),
            };
            if sets_flags(&ins)
                && let Some((cc, t)) = guard.take()
                && pending.is_none()
                && ins.op == Op::AluRmImm(Alu::Cmp)
                && ins.imm >= 0
                && is_alias(ins.rm, &slots)
            {
                let n = match (cc, t) {
                    (7, false) | (6, true) => Some(ins.imm as u64),
                    (3, false) | (2, true) => (ins.imm as u64).checked_sub(1),
                    _ => None,
                };
                if let Some(n) = n {
                    if ins.opsize >= need {
                        return Some(n);
                    }
                    if x64 && ins.opsize == 4 && matches!(ins.rm, Rm::Reg(_)) {
                        pending = Some(n);
                        continue;
                    }
                }
            }
            if let Some(n) = pending {
                let w = writes(&ins);
                if w & regs != 0 {
                    let zero_extends = ins.opsize == 4
                        && matches!(
                            ins.op,
                            Op::Mov
                                | Op::MovImm
                                | Op::Lea
                                | Op::AluRegRm(_)
                                | Op::AluRmReg(_)
                                | Op::AluRmImm(_)
                                | Op::Shift
                        )
                        || ins.op == Op::Movzx;
                    return zero_extends.then_some(n);
                }
                continue;
            }
            if ins.op == Op::AluRmImm(Alu::And)
                && ins.imm >= 0
                && eff(ins.opsize) >= need
                && matches!(ins.rm, Rm::Reg(r) if regs & (1 << r) != 0)
            {
                return Some(ins.imm as u64);
            }
            let w = writes(&ins);
            match ins.op {
                Op::Mov | Op::Movsxd | Op::Movzx if w & regs != 0 => {
                    let src_w = match ins.op {
                        Op::Mov if ins.opsize < 4 => return None,
                        Op::Mov => ins.opsize,
                        Op::Movsxd => 4,
                        _ => ins.opsize,
                    };
                    need = need.min(src_w);
                    regs &= !w;
                    match ins.rm {
                        Rm::Reg(s) => regs |= 1 << s,
                        rm => slots.extend(slot_of(rm)),
                    }
                }
                Op::Store if slot_of(ins.rm).is_some_and(|s| slots.contains(&s)) => {
                    let s = slot_of(ins.rm);
                    slots.retain(|x| Some(*x) != s);
                    if ins.opsize < need.min(4) {
                        return None;
                    }
                    regs |= 1 << ins.reg;
                }
                _ => {
                    regs &= !w;
                    if w & (1 << RSP) != 0 {
                        slots.retain(|s| s.0 != RSP);
                    }
                    if ins.op == Op::Other
                        && let Some(s) = slot_of(ins.rm)
                    {
                        slots.retain(|x| *x != s);
                    }
                }
            }
            if regs == 0 && slots.is_empty() {
                return None;
            }
        }
        None
    }
}

fn sets_flags(ins: &Insn) -> bool {
    !matches!(
        ins.op,
        Op::Mov
            | Op::Store
            | Op::MovImm
            | Op::Movsxd
            | Op::Movzx
            | Op::Movsx
            | Op::Lea
            | Op::Cdqe
            | Op::Push
            | Op::Pop
            | Op::Nop
    )
}

fn add(a: Option<Val>, b: Option<Val>) -> Option<Val> {
    match (a?, b?) {
        (Val::Const(x), Val::Const(y)) => Some(Val::Const(x.wrapping_add(y))),
        (Val::Const(c), Val::Lin { k, var, scale })
        | (Val::Lin { k, var, scale }, Val::Const(c)) => Some(Val::Lin {
            k: k.wrapping_add(c),
            var,
            scale,
        }),
        (Val::Const(c), Val::Load(mut l)) | (Val::Load(mut l), Val::Const(c)) => {
            l.plus = l.plus.wrapping_add(c);
            Some(Val::Load(l))
        }
        _ => None,
    }
}

fn scale(v: Option<Val>, s: u8) -> Option<Val> {
    match v? {
        Val::Const(c) => Some(Val::Const(c.wrapping_mul(s as u64))),
        Val::Lin { k, var, scale } => {
            let sc = scale.checked_mul(s).filter(|&x| x <= 8)?;
            Some(Val::Lin {
                k: k.wrapping_mul(s as u64),
                var,
                scale: sc,
            })
        }
        Val::Load(l) if l.width <= 2 && l.plus == 0 && !l.signed => Some(Val::Lin {
            k: 0,
            var: Root::Table(Box::new(l)),
            scale: s,
        }),
        Val::Load(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;

    /// A flat memory: code and data at 0x1000.., all executable.
    struct Flat(Vec<u8>);
    impl Memory for Flat {
        fn read(&self, va: u64, buf: &mut [u8]) -> usize {
            let Some(off) = va.checked_sub(0x1000) else {
                return 0;
            };
            let off = off as usize;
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

    /// Decode `code` at 0x1000 straight through as one trace (Jccs not taken).
    fn trace(mode: Mode, code: &[u8]) -> Vec<Step> {
        let mut out = Vec::new();
        let mut p = 0;
        while p < code.len() {
            let ins = decode(mode, &code[p..], 0x1000 + p as u64).unwrap();
            out.push(Step {
                va: 0x1000 + p as u64,
                ins,
                taken: (ins.flow == Flow::Jcc).then_some(false),
            });
            p += ins.len as usize;
        }
        out
    }

    #[test]
    fn i386_absolute_table() {
        // 0x1000: cmp eax, 2 ; ja +0 ; jmp [eax*4 + 0x1010] ; table at 0x1010: 3 entries
        let mut code = vec![
            0x83, 0xf8, 0x02, 0x77, 0x00, 0xff, 0x24, 0x85, 0x10, 0x10, 0, 0,
        ];
        code.resize(0x10, 0x90);
        for t in [0x1000u32, 0x1003, 0x1005] {
            code.extend_from_slice(&t.to_le_bytes());
        }
        let tr = trace(Mode::X86, &code[..12]);
        let t = resolve(&tr, Mode::X86, &Flat(code)).unwrap();
        assert_eq!(
            (t.table, t.count, t.targets),
            (0x1010, 3, vec![0x1000, 0x1003, 0x1005])
        );
    }

    #[test]
    fn x64_relative_table_and_refusals() {
        // cmp ecx, 1 ; ja ; mov eax, ecx ; lea rdx, [rip+X] ; movsxd rax, [rdx+rax*4] ;
        // add rax, rdx ; jmp rax ; table: 2 relative entries
        let mut code = vec![
            0x83, 0xf9, 0x01, // cmp ecx, 1
            0x77, 0x00, // ja
            0x89, 0xc8, // mov eax, ecx
            0x48, 0x8d, 0x15, 0, 0, 0, 0, // lea rdx, [rip+disp]
            0x48, 0x63, 0x04, 0x82, // movsxd rax, dword [rdx+rax*4]
            0x48, 0x01, 0xd0, // add rax, rdx
            0xff, 0xe0, // jmp rax
        ];
        let n = code.len();
        let table = 0x1000 + n as u64;
        let disp = (table - (0x1000 + 14)) as u32;
        code[10..14].copy_from_slice(&disp.to_le_bytes());
        for e in [-(n as i32), -(n as i32) + 3] {
            code.extend_from_slice(&e.to_le_bytes());
        }
        let tr = trace(Mode::X64, &code[..n]);
        let t = resolve(&tr, Mode::X64, &Flat(code.clone())).unwrap();
        assert_eq!(
            (t.table, t.count, t.targets),
            (table, 2, vec![0x1000, 0x1003])
        );
        // without the bounds check: refused
        assert_eq!(resolve(&tr[2..], Mode::X64, &Flat(code.clone())), None);
        // taken edge of ja (index > 1): refused
        let mut tr2 = tr.clone();
        tr2[1].taken = Some(true);
        assert_eq!(resolve(&tr2, Mode::X64, &Flat(code.clone())), None);
        // a 64-bit index checked only as 32 bits (no zero-extending move): refused
        let mut tr3 = tr.clone();
        tr3.remove(2);
        assert_eq!(resolve(&tr3, Mode::X64, &Flat(code)), None);
    }

    #[test]
    fn doubling_chain_is_bounded() {
        // 40 x add rax, rax ; jmp rax: each add evaluates rax twice (2^40 without a budget)
        let mut code = [0x48, 0x01, 0xc0].repeat(40);
        code.extend_from_slice(&[0xff, 0xe0]);
        let tr = trace(Mode::X64, &code);
        assert_eq!(resolve(&tr, Mode::X64, &Flat(code)), None);
    }
}
