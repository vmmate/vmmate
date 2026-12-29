//! Reference interpreter: executes one decoded [`Inst`] against a [`CpuState`].
//!
//! It is the semantic ground truth inside VMMate (the JIT falls back to it for anything it does
//! not translate, and the conformance tests compare it against Rosetta) and the tier-0 executor
//! for code that runs once.

use crate::decode::{self, FpOp, FpTy, Inst, Mem, NO_REG, Op, Operand, Pi, Rep, Seg};
use crate::flags::{self, FlagState, sext, size_mask};
use crate::mem;
use crate::state::{CpuState, fl, reg};

pub mod aes;
pub mod avx;
pub mod mmx;
pub mod sse4;

/// Why guest execution stopped abnormally (maps to a Windows exception code at the boundary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// #UD: unsupported or invalid instruction (STATUS_ILLEGAL_INSTRUCTION).
    InvalidOpcode,
    /// #DE (STATUS_INTEGER_DIVIDE_BY_ZERO / STATUS_INTEGER_OVERFLOW).
    DivideError,
    /// INT3 (STATUS_BREAKPOINT).
    Breakpoint,
    /// INT n (Windows: 0x29 fast fail, 0x2c assertion, 0x2d debug service).
    SoftInt(u8),
    /// #GP (misaligned MOVAPS, privileged instruction).
    GeneralProtection,
    /// SYSCALL from guest code (never valid for Windows user code in ARM64EC).
    Syscall,
    /// Access to unmapped/protected memory (STATUS_ACCESS_VIOLATION); address and access kind
    /// in `CpuState::fault_addr`/`fault_info`. Raised by the JIT's guest-fault handler.
    PageFault,
    /// #DB after an instruction executed with the trap flag set (STATUS_SINGLE_STEP); rip is
    /// the next instruction's, TF already cleared (as Windows reports it).
    SingleStep,
    /// #OF: INTO with OF set (STATUS_INTEGER_OVERFLOW); a trap, rip is the next instruction's.
    Overflow,
    /// #BR: BOUND with its index outside the bounds (STATUS_ARRAY_BOUNDS_EXCEEDED).
    BoundRange,
    /// #XM: an SSE instruction raised an exception MXCSR does not mask (audit D4,
    /// [`crate::fpx`]). A fault: rip is the instruction's, its destination is unchanged and
    /// MXCSR has the flags; the Windows record is `fpx::xm_record`.
    SimdFp,
    /// #MF: a waiting x87 instruction, FWAIT or an MMX instruction found an unmasked x87
    /// exception pending (status word ES). rip is that instruction's, `CpuState::x87_fip` the
    /// raising one's; the Windows record is `fpx::mf_record`.
    X87Fp,
}

/// Fetch, decode and execute the instruction at `cpu.rip`.
///
/// # Safety
/// Guest code and every address the instruction touches must be mapped host memory (the guest
/// shares the host address space).
pub unsafe fn step(cpu: &mut CpuState) -> Result<(), Fault> {
    // the instruction may end right before an unreadable page; one that runs into it is an
    // execute fault at that page
    let n = crate::jit::code_avail(cpu.rip);
    if n == 0 {
        cpu.fault_addr = cpu.rip;
        cpu.fault_info = crate::state::fault::EXEC;
        return Err(Fault::PageFault);
    }
    // decoded from one copy: another thread may be rewriting the code (smc.rs foreign steps),
    // and two reads of a byte must not see two values
    let mut copy = [0u8; decode::MAX_LEN];
    let n = n.min(decode::MAX_LEN);
    // SAFETY: n readable bytes at rip, into the stack buffer.
    unsafe { std::ptr::copy_nonoverlapping(cpu.rip as *const u8, copy.as_mut_ptr(), n) };
    // (a WoW64 thread in 64-bit code decodes as 64-bit: CpuState::bits32)
    let i = match decode::decode_mode(&copy[..n], cpu.rip, cpu.bits32 == 1) {
        Ok(i) => i,
        Err(_) if n < decode::MAX_LEN => {
            cpu.fault_addr = (cpu.rip | 0xfff) + 1;
            cpu.fault_info = crate::state::fault::EXEC;
            return Err(Fault::PageFault);
        }
        Err(_) => return Err(Fault::InvalidOpcode),
    };
    // SAFETY: `step`'s contract covers every address `i` touches
    unsafe { exec(cpu, &i) }
}

/// With the trap flag set: run one iteration of the REP string instruction at `cpu.rip`, as
/// x86 does between its single-step traps (SDM vol. 3 17.3.1.4: a REP string instruction
/// traps after each iteration; RIP stays at the instruction while iterations remain). None:
/// the instruction there is not a REP string instruction (the caller runs it whole); a
/// count of 0 completes it with no iteration. Sets EFLAGS.RF while iterations remain, clears
/// it when the instruction completes (the caller leaves RF alone on this path).
///
/// # Safety
/// As [`step`].
pub unsafe fn step_rep_iteration(cpu: &mut CpuState) -> Option<Result<(), Fault>> {
    let n = crate::jit::code_avail(cpu.rip);
    if n == 0 {
        return None;
    }
    // SAFETY: n readable bytes at rip.
    let bytes = unsafe { std::slice::from_raw_parts(cpu.rip as *const u8, n) };
    let i = decode::decode_mode(bytes, cpu.rip, cpu.bits32 == 1).ok()?;
    if i.rep == Rep::None || !matches!(i.op, Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas) {
        return None;
    }
    let at = cpu.rip;
    // the count register is the address size's: ECX in 32-bit code (and RCX = ECX there, the
    // zero-extended GPR invariant, so a write keeps the upper half 0), RCX in 64-bit code;
    // with a 67h prefix (`Inst::addr_ovr`) CX in 32-bit code (ECX's upper half is kept) and
    // ECX in 64-bit code (a write zero-extends into RCX, as every 32-bit register write)
    let narrow = narrow_width(cpu, &i);
    let cmask = match narrow {
        Some(16) => 0xffff,
        Some(_) => 0xffff_ffff,
        None if cpu.bits32 == 1 => 0xffff_ffff,
        None => u64::MAX,
    };
    let count = cpu.gpr[reg::RCX] & cmask;
    if count == 0 {
        cpu.rip = at.wrapping_add(i.len as u64);
        cpu.flags.rflags &= !crate::state::RF;
        return Some(Ok(()));
    }
    let one = Inst {
        rep: Rep::None,
        ..i
    };
    // SAFETY: the caller's contract (as `step`'s).
    if let Err(f) = unsafe { exec(cpu, &one) } {
        return Some(Err(f));
    }
    let left = count - 1;
    cpu.gpr[reg::RCX] = if narrow == Some(16) {
        (cpu.gpr[reg::RCX] & !cmask) | left
    } else {
        left
    };
    let stop = matches!(i.op, Op::Cmps | Op::Scas) && {
        let z = cpu.flags.zf();
        (i.rep == Rep::Rep && !z) || (i.rep == Rep::Repne && z)
    };
    if left != 0 && !stop {
        cpu.rip = at;
        // between iterations RF is set (SDM vol. 3 17.3.1.1), so an execute breakpoint on the
        // instruction fires once, not again on each iteration
        cpu.flags.rflags |= crate::state::RF;
    } else {
        cpu.flags.rflags &= !crate::state::RF;
    }
    Some(Ok(()))
}

/// Before the instruction at `c.rip` runs on a thread with debug registers enabled: does an
/// execute breakpoint fire there (a #DB fault: the instruction has not run, DR6.Bn set)?
/// EFLAGS.RF suppresses it for this one instruction (the run loop clears RF after it).
pub fn dbg_exec_fault(d: &crate::state::DebugCell, c: &CpuState) -> bool {
    if c.flags.rflags & crate::state::RF != 0 {
        return false;
    }
    let b = d.load().exec_hits(c.rip);
    if b != 0 {
        d.report(b, false);
    }
    b != 0
}

/// After an instruction ran one at a time: is there a #DB trap (true: report it, RIP past the
/// instruction)? A data breakpoint its accesses `acc` hit (DR6.Bn) and the trap flag the
/// instruction started with (DR6.BS) make one #DB with both conditions, as on x86 (SDM
/// 17.3.1.2); TF is cleared as Windows reports a single step.
pub fn dbg_trap(
    d: &crate::state::DebugCell,
    c: &mut CpuState,
    acc: Option<([crate::state::Access; 4], usize)>,
    tf: bool,
) -> bool {
    let b = acc.map_or(0, |(a, n)| d.load().data_hits(&a[..n]));
    if b == 0 && !tf {
        return false;
    }
    d.report(b, tf);
    c.flags.rflags &= !crate::state::fl::TF;
    true
}

/// Does the x87 memory form `code` ([`Op::X87`]: opcode & 7 << 8 | reg << 3) write its memory
/// operand? The stores of D9/DB/DD/DF: /1 FISTTP, /2 FST/FIST, /3 FSTP/FISTP, /6 FNSTENV,
/// FNSAVE, FBSTP and /7 FNSTCW, FSTP m80, FNSTSW, FISTP m64 (DB /6 and D9 /1 do not decode).
/// D8/DA/DC/DE (arithmetic) and the loads (/0 /4 /5) only read it.
pub fn x87_mem_writes(code: u16) -> bool {
    let (op, r) = (code >> 8 & 7, code >> 3 & 7);
    matches!(op, 1 | 3 | 5 | 7) && matches!(r, 1 | 2 | 3 | 6 | 7)
}

/// Can `i` write guest memory? Never `false` for an instruction that can: a block of a given-up
/// page ends after each such instruction (`jit::Config::given_up_checks`), so what follows a
/// store into the block's own bytes is entered through the entry check. True for the stack
/// and string stores, MASKMOV's implicit [RDI], every form that exchanges with memory, and
/// any other instruction whose first operand (the destination, in the decoder's order) is
/// memory, unless it is known to only read it.
pub fn may_store(i: &Inst) -> bool {
    let mem = i.ops.iter().any(|o| matches!(o, Operand::Mem(_)));
    match i.op {
        Op::Push
        | Op::Pushf
        | Op::Pusha
        | Op::Enter
        | Op::Call
        | Op::CallInd
        | Op::FarCall
        | Op::Int
        | Op::Int3
        | Op::Into
        | Op::Syscall
        | Op::Movs
        | Op::Stos
        | Op::Maskmovq
        | Op::Maskmovdqu => true,
        Op::Lea
        | Op::Nop
        | Op::Clflush
        | Op::Cmp
        | Op::Test
        | Op::Bt
        | Op::Bound
        | Op::JmpInd
        | Op::Mul
        | Op::Imul1
        | Op::Div
        | Op::Idiv
        | Op::LoadSeg
        | Op::Verr(_)
        | Op::Lar
        | Op::Lsl
        | Op::Comi(..)
        | Op::Ptest(_)
        | Op::Fldcw
        | Op::Ldmxcsr
        | Op::Fxrstor
        | Op::Xrstor
        | Op::Xlat => false,
        Op::X87(code) => mem && x87_mem_writes(code),
        Op::Xchg | Op::Xadd | Op::Cmpxchg | Op::Cmpxchg8b16 | Op::Vmaskmov(_) => mem,
        _ => matches!(i.ops[0], Operand::Mem(_)),
    }
}

/// The memory the instruction at `c.rip` is about to access, for data breakpoints: its explicit
/// memory operands (a destination counts as written unless the instruction only reads it), the
/// stack slots of PUSH/POP/PUSHF/POPF/CALL/RET, PUSHA/POPA's eight slots, LEAVE's saved frame
/// pointer, ENTER's pushed frame pointer, and a string instruction's [RSI]/[RDI] element (one
/// iteration: the run loop steps REP forms one at a time). Not covered: forms decoded without
/// an operand size (FXSAVE/XSAVE areas), gathers, far transfers' frames (CALLF/RETF/IRET), ENTER's nested frame-pointer copies
/// (level > 0), and the stack slots of INT/exception frames. Up to 4 accesses.
///
/// # Safety
/// As [`step`] (the instruction bytes at `c.rip` are read).
pub unsafe fn dbg_accesses(c: &CpuState) -> ([crate::state::Access; 4], usize) {
    let mut out = [(0, 0, false); 4];
    let mut n = 0;
    let mut push = |a: u64, l: u64, w: bool| {
        if n < 4 {
            out[n] = (a, l, w);
            n += 1;
        }
    };
    let avail = crate::jit::code_avail(c.rip);
    if avail == 0 {
        return (out, 0);
    }
    // SAFETY: avail readable bytes at rip.
    let bytes = unsafe { std::slice::from_raw_parts(c.rip as *const u8, avail) };
    let Ok(i) = decode::decode_mode(bytes, c.rip, c.bits32 == 1) else {
        return (out, 0);
    };
    let w32 = c.bits32 == 1;
    let addr = |v: u64| if w32 { v & 0xffff_ffff } else { v };
    let read_only = matches!(
        i.op,
        Op::Cmp
            | Op::Test
            | Op::Bt
            | Op::Push
            | Op::JmpInd
            | Op::CallInd
            | Op::Mul
            | Op::Imul1
            | Op::Div
            | Op::Idiv
            | Op::LoadSeg
            | Op::Verr(_)
            | Op::Clflush
            | Op::Comi(..)
            | Op::Ptest(_)
            | Op::Fldcw
            | Op::Ldmxcsr
            | Op::Fxrstor
            | Op::Xlat
    ) || matches!(i.op, Op::X87(code) if !x87_mem_writes(code));
    for (k, o) in i.ops.iter().enumerate() {
        if let Operand::Mem(m) = o
            && m.size != 0
        {
            // XLAT reads [RBX + AL]: AL joins the offset as in `exec`
            let m = match i.op {
                Op::Xlat => Mem {
                    disp: m.disp.wrapping_add((c.gpr[0] & 0xff) as i64),
                    ..*m
                },
                _ => *m,
            };
            push(ea(c, &m), m.size as u64, k == 0 && !read_only);
        }
    }
    let slot = if w32 { 4 } else { 8 };
    let sp = c.gpr[reg::RSP];
    match i.op {
        Op::Push | Op::Pushf | Op::Enter => {
            push(addr(sp.wrapping_sub(i.size as u64)), i.size as u64, true)
        }
        Op::Call | Op::CallInd => push(addr(sp.wrapping_sub(slot)), slot, true),
        Op::Pop | Op::Popf => push(addr(sp), i.size as u64, false),
        Op::Leave => push(addr(c.gpr[reg::RBP]), i.size as u64, false),
        Op::Pusha => push(
            addr(sp.wrapping_sub(8 * i.size as u64)),
            8 * i.size as u64,
            true,
        ),
        Op::Popa => push(addr(sp), 8 * i.size as u64, false),
        Op::Ret => push(addr(sp), slot, false),
        Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas => {
            let addr = |v: u64| match narrow_width(c, &i) {
                Some(16) => v & 0xffff,
                Some(_) => v & 0xffff_ffff,
                None => addr(v),
            };
            let si = addr(c.gpr[reg::RSI]).wrapping_add(string_src_base(c, &i));
            let (di, sz) = (addr(c.gpr[reg::RDI]), i.size as u64);
            match i.op {
                Op::Movs => {
                    push(si, sz, false);
                    push(di, sz, true);
                }
                Op::Stos => push(di, sz, true),
                Op::Lods => push(si, sz, false),
                Op::Cmps => {
                    push(si, sz, false);
                    push(di, sz, false);
                }
                _ => push(di, sz, false),
            }
        }
        _ => {}
    }
    (out, n)
}

#[inline]
fn gpr_get(c: &CpuState, num: u8, size: u8) -> u64 {
    c.gpr[num as usize] & size_mask(size as u64)
}

#[inline]
fn gpr_set(c: &mut CpuState, num: u8, size: u8, v: u64) {
    let r = &mut c.gpr[num as usize];
    *r = match size {
        8 => v,
        4 => v as u32 as u64,
        2 => (*r & !0xffff) | (v & 0xffff),
        _ => (*r & !0xff) | (v & 0xff),
    };
}

/// Effective address of a memory operand (segment base included).
#[inline]
pub fn ea(c: &CpuState, m: &Mem) -> u64 {
    ea_byte(c, m, 0)
}

/// Address of byte `k` of a memory operand: the offset (base + index + displacement + k) wraps
/// at 4 GB under 32-bit addressing, as the flat 32-bit segment does on hardware, and only then
/// is the segment base added. For accesses that go byte by byte (MASKMOVDQU, MASKMOVQ): adding
/// `k` to [`ea`] would carry an addr32 operand at 0xffff_fff8 past 4 GB.
#[inline]
pub fn ea_byte(c: &CpuState, m: &Mem, k: u64) -> u64 {
    let mut a = (m.disp as u64).wrapping_add(k);
    if m.base != NO_REG {
        a = a.wrapping_add(c.gpr[m.base as usize]);
    }
    if m.index != NO_REG {
        a = a.wrapping_add(c.gpr[m.index as usize] << m.scale);
    }
    if m.addr32 {
        a = a as u32 as u64;
    }
    match m.seg {
        Seg::None => a,
        Seg::Fs => a.wrapping_add(c.fs_base),
        Seg::Gs => a.wrapping_add(c.gs_base),
    }
}

/// MASKMOVDQU / MASKMOVQ: byte `k` of `data` goes to byte `k` of `m` where `mask[k]` has bit 7
/// set. All or nothing, as on hardware: before any byte is stored, the first and last selected
/// bytes of each address-contiguous run are probed for writing, so a fault leaves memory
/// unchanged and the instruction restartable. Without a wrap there is one run (16 bytes span
/// two pages at most: its ends' pages). An addr32 operand wrapping at 4 GB splits the bytes
/// into two runs (before the wrap: up to the segment base + 4 GB; after it: from the segment
/// base), each on up to two pages when the segment base is not page-aligned, so up to four
/// pages; probing both ends of both runs covers them all.
///
/// # Safety
/// As every interpreter memory access: a fault on a guest address is the guest's (jit/fault.rs).
pub(crate) unsafe fn masked_store(c: &CpuState, m: &Mem, data: &[u8], mask: &[u8]) {
    let sel = |k: &usize| mask[*k] & 0x80 != 0;
    let (Some(first), Some(last)) = ((0..data.len()).find(sel), (0..data.len()).rfind(sel)) else {
        return;
    };
    // SAFETY: guest addresses (this fn's contract); the probes store nothing.
    unsafe {
        for a in probe_points((first..=last).filter(sel).map(|k| ea_byte(c, m, k as u64))) {
            mem::probe_write(a);
        }
        for k in (first..=last).filter(sel) {
            mem::write(ea_byte(c, m, k as u64), 1, data[k] as u64);
        }
    }
}

/// The addresses to probe before a byte-by-byte store to `addrs` (ascending byte order): the
/// first and last address of each run of consecutive addresses (at most two runs for one
/// operand: an addr32 wrap at 4 GB starts the second), at most four points.
fn probe_points(addrs: impl Iterator<Item = u64>) -> impl Iterator<Item = u64> {
    let mut pts = [0u64; 4];
    let mut n = 0usize;
    let mut prev: Option<u64> = None;
    for a in addrs {
        match prev {
            None => {
                pts[0] = a;
                n = 1;
            }
            // a gap between selected bytes of one run (unselected bytes) is still contiguous
            // when the address grows by the byte distance; ea_byte's only discontinuity is the
            // wrap, where the address drops
            Some(p) if a > p && a - p <= 16 => {}
            Some(p) => {
                if n < 4 && pts[n - 1] != p {
                    pts[n] = p;
                    n += 1;
                }
                if n < 4 {
                    pts[n] = a;
                    n += 1;
                }
            }
        }
        prev = Some(a);
    }
    if let Some(p) = prev
        && n < 4
        && pts[n - 1] != p
    {
        pts[n] = p;
        n += 1;
    }
    pts.into_iter().take(n)
}

#[inline]
unsafe fn get(c: &CpuState, o: &Operand, size: u8) -> u64 {
    match *o {
        Operand::Gpr { num, size: s } => gpr_get(c, num, s),
        Operand::High8(n) => (c.gpr[n as usize] >> 8) & 0xff,
        // SAFETY: a memory operand: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        Operand::Mem(ref m) => unsafe { mem::read(ea(c, m), size) },
        Operand::Imm(v) => v as u64 & size_mask(size as u64),
        Operand::Xmm(n) => c.xmm[n as usize][0] & size_mask(size as u64),
        Operand::Mmx(n) => crate::x87::mmx_get(c, n) & size_mask(size as u64),
        Operand::None => 0,
    }
}

#[inline]
unsafe fn set(c: &mut CpuState, o: &Operand, size: u8, v: u64) {
    match *o {
        Operand::Gpr { num, size: s } => gpr_set(c, num, s, v),
        Operand::High8(n) => {
            let r = &mut c.gpr[n as usize];
            *r = (*r & !0xff00) | ((v & 0xff) << 8);
        }
        // SAFETY: a memory operand: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        Operand::Mem(ref m) => unsafe { mem::write(ea(c, m), size, v) },
        Operand::Xmm(n) => c.xmm[n as usize] = [v & size_mask(size as u64), 0],
        _ => {}
    }
}

/// Read-modify-write of `dst`; atomic when `lock` and `dst` is memory. Returns (old, new).
unsafe fn rmw(
    c: &mut CpuState,
    dst: &Operand,
    size: u8,
    lock: bool,
    mut f: impl FnMut(u64) -> u64,
) -> (u64, u64) {
    // SAFETY: the destination and its locked access are guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        if let (true, Operand::Mem(m)) = (lock, dst) {
            let a = ea(c, m);
            return mem::rmw(a, size, |v| f(v) & size_mask(size as u64));
        }
        let old = get(c, dst, size);
        let new = f(old) & size_mask(size as u64);
        set(c, dst, size, new);
        (old, new)
    }
}

unsafe fn push(c: &mut CpuState, size: u8, v: u64) {
    let sp = c.gpr[reg::RSP].wrapping_sub(size as u64);
    // SAFETY: the guest stack is guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe { mem::write(sp, size, v) };
    c.gpr[reg::RSP] = sp;
}

unsafe fn pop(c: &mut CpuState, size: u8) -> u64 {
    let sp = c.gpr[reg::RSP];
    // SAFETY: the guest stack is guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    let v = unsafe { mem::read(sp, size) };
    c.gpr[reg::RSP] = sp.wrapping_add(size as u64);
    v
}

fn xmm_bytes(v: [u64; 2]) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&v[0].to_le_bytes());
    b[8..].copy_from_slice(&v[1].to_le_bytes());
    b
}

fn xmm_from(b: [u8; 16]) -> [u64; 2] {
    let mut lo = [0u8; 8];
    let mut hi = [0u8; 8];
    lo.copy_from_slice(&b[..8]);
    hi.copy_from_slice(&b[8..]);
    [u64::from_le_bytes(lo), u64::from_le_bytes(hi)]
}

/// Read an xmm/m operand (memory: `m.size` bytes, zero-extended). Legacy-SSE 16-byte memory
/// operands must be aligned (#GP otherwise); MOVDQU/MOVUPS use [`xget_raw`].
unsafe fn xget(c: &CpuState, o: &Operand) -> Result<[u64; 2], Fault> {
    if let Operand::Mem(m) = o
        && m.size == 16
        && !ea(c, m).is_multiple_of(16)
    {
        return Err(Fault::GeneralProtection);
    }
    // SAFETY: as `xget_raw`'s contract, which this fn has too (alignment checked above)
    unsafe { xget_raw(c, o) }
}

unsafe fn xget_raw(c: &CpuState, o: &Operand) -> Result<[u64; 2], Fault> {
    Ok(match *o {
        Operand::Xmm(n) => c.xmm[n as usize],
        Operand::Mem(ref m) => {
            let a = ea(c, m);
            // SAFETY: a memory operand of `m.size` bytes at `a`: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
            unsafe {
                match m.size {
                    16 => mem::read128(a),
                    s => [mem::read(a, s), 0],
                }
            }
        }
        _ => [0, 0],
    })
}

/// Lane accessor helpers on a 128-bit value.
fn lane(v: [u64; 2], w: u8, i: usize) -> u64 {
    let bits = w as usize * 8;
    let bit = i * bits;
    let word = v[bit / 64];
    if bits == 64 {
        word
    } else {
        (word >> (bit % 64)) & ((1u64 << bits) - 1)
    }
}

fn set_lane(v: &mut [u64; 2], w: u8, i: usize, x: u64) {
    let bits = w as usize * 8;
    let bit = i * bits;
    let word = &mut v[bit / 64];
    if bits == 64 {
        *word = x;
    } else {
        let m = ((1u64 << bits) - 1) << (bit % 64);
        *word = (*word & !m) | ((x << (bit % 64)) & m);
    }
}

fn map_lanes(a: [u64; 2], b: [u64; 2], w: u8, f: impl Fn(u64, u64) -> u64) -> [u64; 2] {
    let mut r = [0u64; 2];
    for i in 0..16 / w as usize {
        set_lane(&mut r, w, i, f(lane(a, w, i), lane(b, w, i)));
    }
    r
}

fn sat_s(v: i64, w: u8) -> u64 {
    let bits = w as u32 * 8;
    let max = (1i64 << (bits - 1)) - 1;
    let min = -(1i64 << (bits - 1));
    (v.clamp(min, max) as u64) & size_mask(w as u64)
}

fn sat_u(v: i64, w: u8) -> u64 {
    let max = size_mask(w as u64) as i64;
    v.clamp(0, max) as u64
}

// --- x86 floating point semantics (SSE) ---

const F32_QNAN: u32 = 0x0040_0000;
const F64_QNAN: u64 = 0x0008_0000_0000_0000;
/// x86 "real indefinite" (default NaN): negative quiet NaN.
const F32_INDEF: u32 = 0xffc0_0000;
const F64_INDEF: u64 = 0xfff8_0000_0000_0000;

/// The host FP operations whose flags become MXCSR's (`Fpsr::Collect`), as inline asm. Plain
/// Rust float arithmetic may be speculated, merged or reordered by LLVM (it assumes the FP
/// environment is never read): release builds computed `v as f32` beside `v as f64` for
/// CVTSI2SD (a spurious PE) and lost SQRT's IE. Volatile asm runs exactly where written, after
/// the FPSR read before the instruction and before the one after it.
mod hw {
    macro_rules! bin {
        ($name:ident, $t:ty, $ins:literal, $m:literal) => {
            #[inline(always)]
            pub fn $name(a: $t, b: $t) -> $t {
                let r: $t;
                // SAFETY: one FP instruction on registers.
                unsafe {
                    std::arch::asm!(concat!($ins, " {r:", $m, "}, {a:", $m, "}, {b:", $m, "}"),
                        r = lateout(vreg) r, a = in(vreg) a, b = in(vreg) b, options(nomem, nostack))
                };
                r
            }
        };
    }
    bin!(add_s, f32, "fadd", "s");
    bin!(sub_s, f32, "fsub", "s");
    bin!(mul_s, f32, "fmul", "s");
    bin!(div_s, f32, "fdiv", "s");
    bin!(add_d, f64, "fadd", "d");
    bin!(sub_d, f64, "fsub", "d");
    bin!(mul_d, f64, "fmul", "d");
    bin!(div_d, f64, "fdiv", "d");

    macro_rules! un {
        ($name:ident, $from:ty, $to:ty, $ins:literal, $rm:literal, $am:literal, $cls:ident) => {
            #[inline(always)]
            pub fn $name(a: $from) -> $to {
                let r: $to;
                // SAFETY: one FP instruction on registers.
                unsafe {
                    std::arch::asm!(concat!($ins, " {r:", $rm, "}, {a", $am, "}"),
                        r = lateout(vreg) r, a = in($cls) a, options(nomem, nostack))
                };
                r
            }
        };
    }
    un!(sqrt_s, f32, f32, "fsqrt", "s", ":s", vreg);
    un!(sqrt_d, f64, f64, "fsqrt", "d", ":d", vreg);
    un!(d_to_s, f64, f32, "fcvt", "s", ":d", vreg);
    un!(i64_to_s, i64, f32, "scvtf", "s", "", reg);
    un!(i64_to_d, i64, f64, "scvtf", "d", "", reg);

    // The same under a given FPCR (MXCSR's rounding control, `super::fpcr_rmode`), returning
    // the operation's own FPSR flags and leaving FPSR and FPCR as they were: the interpreter's
    // path when MXCSR's controls are not the default (x86-emulator.md 10.15). FPCR is written
    // only for a directed RC (an MSR FPCR costs ~30 ns): the interpreter runs under the host's
    // default FPCR (the run loop, jit's helper_fp).
    macro_rules! binx {
        ($name:ident, $t:ty, $ins:literal, $m:literal) => {
            #[inline(always)]
            pub fn $name(a: $t, b: $t, fpcr: u64) -> ($t, u64) {
                let r: $t;
                let fl: u64;
                // SAFETY: one FP instruction on registers between saving and restoring this
                // thread's FPCR and FPSR.
                unsafe {
                    std::arch::asm!(
                        "mrs {old}, fpcr",
                        "cbz {f}, 2f",
                        "msr fpcr, {f}",
                        "2:",
                        "mrs {s0}, fpsr",
                        "msr fpsr, xzr",
                        concat!($ins, " {r:", $m, "}, {a:", $m, "}, {b:", $m, "}"),
                        "mrs {fl}, fpsr",
                        "msr fpsr, {s0}",
                        "cbz {f}, 3f",
                        "msr fpcr, {old}",
                        "3:",
                        r = out(vreg) r, a = in(vreg) a, b = in(vreg) b, f = in(reg) fpcr,
                        old = out(reg) _, s0 = out(reg) _, fl = out(reg) fl,
                        options(nomem, nostack))
                };
                (r, fl)
            }
        };
    }
    binx!(add_sx, f32, "fadd", "s");
    binx!(sub_sx, f32, "fsub", "s");
    binx!(mul_sx, f32, "fmul", "s");
    binx!(div_sx, f32, "fdiv", "s");
    binx!(add_dx, f64, "fadd", "d");
    binx!(sub_dx, f64, "fsub", "d");
    binx!(mul_dx, f64, "fmul", "d");
    binx!(div_dx, f64, "fdiv", "d");

    macro_rules! unx {
        ($name:ident, $from:ty, $to:ty, $ins:literal, $rm:literal, $am:literal, $cls:ident) => {
            #[inline(always)]
            pub fn $name(a: $from, fpcr: u64) -> ($to, u64) {
                let r: $to;
                let fl: u64;
                // SAFETY: as `binx`.
                unsafe {
                    std::arch::asm!(
                        "mrs {old}, fpcr",
                        "cbz {f}, 2f",
                        "msr fpcr, {f}",
                        "2:",
                        "mrs {s0}, fpsr",
                        "msr fpsr, xzr",
                        concat!($ins, " {r:", $rm, "}, {a", $am, "}"),
                        "mrs {fl}, fpsr",
                        "msr fpsr, {s0}",
                        "cbz {f}, 3f",
                        "msr fpcr, {old}",
                        "3:",
                        r = out(vreg) r, a = in($cls) a, f = in(reg) fpcr,
                        old = out(reg) _, s0 = out(reg) _, fl = out(reg) fl,
                        options(nomem, nostack))
                };
                (r, fl)
            }
        };
    }
    unx!(sqrt_sx, f32, f32, "fsqrt", "s", ":s", vreg);
    unx!(sqrt_dx, f64, f64, "fsqrt", "d", ":d", vreg);
    unx!(d_to_sx, f64, f32, "fcvt", "s", ":d", vreg);
    unx!(i64_to_sx, i64, f32, "scvtf", "s", "", reg);
    unx!(i64_to_dx, i64, f64, "scvtf", "d", "", reg);

    macro_rules! fmax {
        ($name:ident, $t:ty, $m:literal) => {
            /// `c + a * b`, one rounding, under `fpcr` (as `binx`).
            #[inline(always)]
            pub fn $name(a: $t, b: $t, c: $t, fpcr: u64) -> ($t, u64) {
                let r: $t;
                let fl: u64;
                // SAFETY: as `binx`.
                unsafe {
                    std::arch::asm!(
                        "mrs {old}, fpcr",
                        "cbz {f}, 2f",
                        "msr fpcr, {f}",
                        "2:",
                        "mrs {s0}, fpsr",
                        "msr fpsr, xzr",
                        concat!("fmadd {r:", $m, "}, {a:", $m, "}, {b:", $m, "}, {c:", $m, "}"),
                        "mrs {fl}, fpsr",
                        "msr fpsr, {s0}",
                        "cbz {f}, 3f",
                        "msr fpcr, {old}",
                        "3:",
                        r = out(vreg) r, a = in(vreg) a, b = in(vreg) b, c = in(vreg) c,
                        f = in(reg) fpcr, old = out(reg) _, s0 = out(reg) _, fl = out(reg) fl,
                        options(nomem, nostack))
                };
                (r, fl)
            }
        };
    }
    fmax!(fmadd_sx, f32, "s");
    fmax!(fmadd_dx, f64, "d");
}

// --- MXCSR's controls (RC, FTZ, DAZ) in the interpreter (x86-emulator.md 10.15) ---
//
// The default (round to nearest, no flushing) runs the plain host operations above. Otherwise
// each operation runs under FPCR's RMode for MXCSR.RC with FPCR.FZ clear, and FTZ/DAZ are done
// here with x86's exact rules (ARM's FZ flushes inputs and outputs together and detects
// tininess before rounding; x86 splits them and detects it after rounding):
// - DAZ: a denormal operand is a zero of its sign, and raises no DE (SDM vol. 1 10.2.3.4);
// - FTZ (UE masked): a result that is tiny after rounding (rounded to the format's precision
//   with an unbounded exponent, it is below the smallest normal) is a zero of the result's
//   sign, with UE and PE (SDM vol. 1 10.2.3.3, 4.9.1.5);
// - without FTZ, UE only for results tiny after rounding and inexact.

const MX_OE: u32 = 8;
const MX_UE: u32 = 0x10;
const MX_FTZ: u32 = 0x8000;
/// Bit of [`MX_CTL`] beside MXCSR's controls while an instruction runs with an exception
/// unmasked ([`exec_unmasked`]): every operation takes the path that returns its own flags.
/// [`MX_OE`] and [`MX_UE`] are set there too when MXCSR does not mask them.
const MX_FORCE: u32 = 1;
/// In [`MX_CTL`] (above MXCSR's bits): [`CpuState::simdl`], RCP/RSQRT as [`crate::simdl`].
const MX_SIMDL: u32 = 1 << 20;

fn mx_simdl(c: &CpuState) -> u32 {
    if c.simdl != 0 { MX_SIMDL } else { 0 }
}
const MX_DAZ: u32 = 0x40;

/// FPCR's RMode bits for MXCSR.RC (x86 RC 1 = down, 2 = up; ARM RMode 1 = up (RP), 2 = down
/// (RM)), as Wine's `mxcsr_to_fpcsr`.
pub(crate) fn fpcr_rmode(mxcsr: u32) -> u64 {
    [0u64, 2, 1, 3][(mxcsr >> 13) as usize & 3] << 22
}

fn ftz_on() -> bool {
    MX_CTL.get() & MX_FTZ != 0
}

/// A denormal float as a zero of its sign under DAZ.
pub(crate) fn daz32(v: u32) -> u32 {
    if daz_on() && v & 0x7f80_0000 == 0 {
        v & 0x8000_0000
    } else {
        v
    }
}

pub(crate) fn daz64(v: u64) -> u64 {
    if daz_on() && v & 0x7ff0_0000_0000_0000 == 0 {
        v & 0x8000_0000_0000_0000
    } else {
        v
    }
}

/// MXCSR flag bits for FPSR's IOC..IXC.
fn host_mx(fl: u64) -> u32 {
    (fl & 1) as u32 | ((fl & 0x1e) as u32) << 1
}

/// x86's result and flags (raised) for a host result `r` of a `w`-byte format computed under
/// MXCSR.RC with host flags `fl` (module notes above). `band`: whether a result rounded to the
/// smallest normal (with UFC: the exact value is below it) is tiny after rounding too.
///
/// An unmasked overflow or underflow follows other rules (measured, plan X86-ABI-3-D4 section
/// 3): underflow is raised for any tiny result, exact ones too, and FTZ plays no part; PE
/// accompanies either only when the result rounded with an unbounded exponent is inexact,
/// which `unb` answers. The instruction faults then, so the value returned does not matter.
fn finish(w: u8, r: u64, fl: u64, band: impl FnOnce() -> bool, unb: impl FnOnce() -> bool) -> u64 {
    let (sign, minn) = if w == 4 {
        (1u64 << 31, 0x80_0000u64)
    } else {
        (1 << 63, 1 << 52)
    };
    let mag = r & !sign;
    let mut x = host_mx(fl);
    let ufc = fl & 8 != 0;
    let tiny = (mag != 0 && mag < minn) || (ufc && (mag == 0 || (mag == minn && band())));
    let ctl = MX_CTL.get();
    let over = ctl & MX_OE != 0 && x & MX_OE != 0;
    if over || (ctl & MX_UE != 0 && tiny) {
        let class = if over { MX_OE } else { MX_UE };
        let pe = if unb() { MX_PE } else { 0 };
        raise_mx((x & !(MX_OE | MX_UE | MX_PE)) | class | pe);
        return r;
    }
    if tiny && ftz_on() {
        raise_mx(x | MX_UE | MX_PE);
        return r & sign;
    }
    if ufc && !tiny {
        x &= !MX_UE;
    }
    raise_mx(x);
    r
}

/// 2^64 and 2^128: scaling an operand by these is exact, and moves a result near the smallest
/// normal into the normal range, where the host's rounding is the unbounded-exponent one.
const SCALE32: f32 = 18_446_744_073_709_551_616.0;
const SCALE64: f64 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0;

/// [`finish`]'s band test for MUL/DIV (the only basic operations whose result can round up to
/// the smallest normal from below: tiny sums are exact).
fn band32(op: FpOp, a: f32, b: f32, f: u64) -> bool {
    let r = match op {
        FpOp::Mul => {
            let (x, y) = if a.abs() <= b.abs() { (a, b) } else { (b, a) };
            hw::mul_sx(x * SCALE32, y, f).0
        }
        FpOp::Div => hw::div_sx(a * SCALE32, b, f).0,
        _ => return false,
    };
    r.abs() < f32::MIN_POSITIVE * SCALE32
}

fn band64(op: FpOp, a: f64, b: f64, f: u64) -> bool {
    let r = match op {
        FpOp::Mul => {
            let (x, y) = if a.abs() <= b.abs() { (a, b) } else { (b, a) };
            hw::mul_dx(x * SCALE64, y, f).0
        }
        FpOp::Div => hw::div_dx(a * SCALE64, b, f).0,
        _ => return false,
    };
    r.abs() < f64::MIN_POSITIVE * SCALE64
}

/// `x` scaled by a power of two into [1, 2): whether a product or quotient is exact at the
/// format's precision does not depend on its operands' exponents.
fn unit32(x: f32) -> f32 {
    let b = x.to_bits();
    let (e, m) = (b >> 23 & 0xff, b & 0x7f_ffff);
    if e == 0xff || b << 1 == 0 {
        return x;
    }
    let m = if e == 0 {
        (m << (m.leading_zeros() - 8)) & 0x7f_ffff
    } else {
        m
    };
    f32::from_bits((b & 0x8000_0000) | 127 << 23 | m)
}

fn unit64(x: f64) -> f64 {
    let b = x.to_bits();
    let (e, m) = (b >> 52 & 0x7ff, b & 0xf_ffff_ffff_ffff);
    if e == 0x7ff || b << 1 == 0 {
        return x;
    }
    let m = if e == 0 {
        (m << (m.leading_zeros() - 11)) & 0xf_ffff_ffff_ffff
    } else {
        m
    };
    f64::from_bits((b & 0x8000_0000_0000_0000) | 1023 << 52 | m)
}

/// [`finish`]'s `unb` for the basic operations: the result that overflowed or is tiny would be
/// inexact with an unbounded exponent. Products and quotients are computed again on operands
/// scaled into [1, 2). An overflowing sum is computed on halved operands; with a denormal
/// operand it is inexact anyway (and the halving would not be exact). Tiny sums are exact.
fn unb32(op: FpOp, a: f32, b: f32, f: u64) -> bool {
    let den = |v: f32| v != 0.0 && v.to_bits() & 0x7f80_0000 == 0;
    let fl = match op {
        FpOp::Mul => hw::mul_sx(unit32(a), unit32(b), f).1,
        FpOp::Div => hw::div_sx(unit32(a), unit32(b), f).1,
        FpOp::Add | FpOp::Sub if den(a) || den(b) => return true,
        FpOp::Add => hw::add_sx(a * 0.5, b * 0.5, f).1,
        FpOp::Sub => hw::sub_sx(a * 0.5, b * 0.5, f).1,
        _ => return false,
    };
    fl & 0x10 != 0
}

fn unb64(op: FpOp, a: f64, b: f64, f: u64) -> bool {
    let den = |v: f64| v != 0.0 && v.to_bits() & 0x7ff0_0000_0000_0000 == 0;
    let fl = match op {
        FpOp::Mul => hw::mul_dx(unit64(a), unit64(b), f).1,
        FpOp::Div => hw::div_dx(unit64(a), unit64(b), f).1,
        FpOp::Add | FpOp::Sub if den(a) || den(b) => return true,
        FpOp::Add => hw::add_dx(a * 0.5, b * 0.5, f).1,
        FpOp::Sub => hw::sub_dx(a * 0.5, b * 0.5, f).1,
        _ => return false,
    };
    fl & 0x10 != 0
}

/// ADD/SUB/MUL/DIV/SQRT (`b` the SQRT operand) on the host, by MXCSR's controls.
fn arith32(op: FpOp, a: f32, b: f32) -> u32 {
    let ctl = MX_CTL.get();
    if ctl == 0 {
        return match op {
            FpOp::Add => hw::add_s(a, b),
            FpOp::Sub => hw::sub_s(a, b),
            FpOp::Mul => hw::mul_s(a, b),
            FpOp::Sqrt => hw::sqrt_s(b),
            _ => hw::div_s(a, b),
        }
        .to_bits();
    }
    let f = fpcr_rmode(ctl);
    let (r, fl) = match op {
        FpOp::Add => hw::add_sx(a, b, f),
        FpOp::Sub => hw::sub_sx(a, b, f),
        FpOp::Mul => hw::mul_sx(a, b, f),
        FpOp::Sqrt => hw::sqrt_sx(b, f),
        _ => hw::div_sx(a, b, f),
    };
    finish(
        4,
        r.to_bits() as u64,
        fl,
        || band32(op, a, b, f),
        || unb32(op, a, b, f),
    ) as u32
}

fn arith64(op: FpOp, a: f64, b: f64) -> u64 {
    let ctl = MX_CTL.get();
    if ctl == 0 {
        return match op {
            FpOp::Add => hw::add_d(a, b),
            FpOp::Sub => hw::sub_d(a, b),
            FpOp::Mul => hw::mul_d(a, b),
            FpOp::Sqrt => hw::sqrt_d(b),
            _ => hw::div_d(a, b),
        }
        .to_bits();
    }
    let f = fpcr_rmode(ctl);
    let (r, fl) = match op {
        FpOp::Add => hw::add_dx(a, b, f),
        FpOp::Sub => hw::sub_dx(a, b, f),
        FpOp::Mul => hw::mul_dx(a, b, f),
        FpOp::Sqrt => hw::sqrt_dx(b, f),
        _ => hw::div_dx(a, b, f),
    };
    finish(
        8,
        r.to_bits(),
        fl,
        || band64(op, a, b, f),
        || unb64(op, a, b, f),
    )
}

/// FMA `c + a * b` (one rounding) by MXCSR's controls, for interp::avx (operands already
/// checked for NaNs and made zeros by DAZ); `plain` computes the default case. PE beside an
/// unmasked overflow or underflow ([`finish`]'s `unb`): the single-precision form is judged
/// on the same operation in double precision, the double-precision form takes the host's
/// inexact flag, which an overflow always sets (a deviation: a CPU leaves PE clear when the
/// result is exact with an unbounded exponent).
pub(crate) fn fma32(a: f32, b: f32, c: f32, plain: impl FnOnce() -> f32) -> u32 {
    let ctl = MX_CTL.get();
    if ctl == 0 {
        return plain().to_bits();
    }
    let f = fpcr_rmode(ctl);
    let (r, fl) = hw::fmadd_sx(a, b, c, f);
    finish(
        4,
        r.to_bits() as u64,
        fl,
        || {
            let (x, y) = if a.abs() <= b.abs() { (a, b) } else { (b, a) };
            let cs = c * SCALE32;
            cs.is_finite()
                && hw::fmadd_sx(x * SCALE32, y, cs, f).0.abs() < f32::MIN_POSITIVE * SCALE32
        },
        || {
            let (wide, wfl) = hw::fmadd_dx(a as f64, b as f64, c as f64, f);
            wfl & 0x10 != 0 || wide.to_bits() & 0x1fff_ffff != 0
        },
    ) as u32
}

pub(crate) fn fma64(a: f64, b: f64, c: f64, plain: impl FnOnce() -> f64) -> u64 {
    let ctl = MX_CTL.get();
    if ctl == 0 {
        return plain().to_bits();
    }
    let f = fpcr_rmode(ctl);
    let (r, fl) = hw::fmadd_dx(a, b, c, f);
    finish(
        8,
        r.to_bits(),
        fl,
        || {
            let (x, y) = if a.abs() <= b.abs() { (a, b) } else { (b, a) };
            let cs = c * SCALE64;
            cs.is_finite()
                && hw::fmadd_dx(x * SCALE64, y, cs, f).0.abs() < f64::MIN_POSITIVE * SCALE64
        },
        || fl & 0x10 != 0,
    )
}

/// Integer -> float (CVTSI2SS/SD, CVTDQ2PS, CVTPI2PS), rounded by MXCSR.RC.
pub(crate) fn i_to_s(v: i64) -> u32 {
    let ctl = MX_CTL.get();
    if ctl & (0x6000 | MX_FORCE) == 0 {
        return hw::i64_to_s(v).to_bits();
    }
    let (r, fl) = hw::i64_to_sx(v, fpcr_rmode(ctl));
    raise_mx(host_mx(fl));
    r.to_bits()
}

fn i_to_d(v: i64) -> u64 {
    let ctl = MX_CTL.get();
    if ctl & (0x6000 | MX_FORCE) == 0 {
        return hw::i64_to_d(v).to_bits();
    }
    let (r, fl) = hw::i64_to_dx(v, fpcr_rmode(ctl));
    raise_mx(host_mx(fl));
    r.to_bits()
}

fn f32_op(op: FpOp, a: u32, b: u32) -> u32 {
    // DAZ (RCP/RSQRT take denormals as zeros anyway)
    let (a, b) = (daz32(a), daz32(b));
    match op {
        FpOp::Rcp | FpOp::Rsqrt => {}
        FpOp::Min | FpOp::Max => sse_in32(a, b, true),
        // a negative operand is invalid (IE), which takes precedence over DE
        // (explicitly too, as for the other invalid operands)
        FpOp::Sqrt if b >> 31 != 0 && b << 1 != 0 && !f32::from_bits(b).is_nan() => raise_mx(MX_IE),
        FpOp::Sqrt => sse_in32(b, b, false),
        // a zero divisor raises ZE, which takes precedence over DE
        FpOp::Div if b << 1 == 0 => {
            if a & 0x7fc0_0000 == 0x7f80_0000 && a & 0x3f_ffff != 0 {
                raise_mx(MX_IE);
            }
        }
        _ => sse_in32(a, b, false),
    }
    let (fa, fb) = (f32::from_bits(a), f32::from_bits(b));
    match op {
        // x86 gives a 12-bit approximation (|rel. error| <= 1.5 * 2^-12; the exact bits differ
        // between vendors); this returns the correctly rounded value, which is within it.
        // Denormal inputs count as zero; results that would be denormal are zero.
        FpOp::Rcp | FpOp::Rsqrt => {
            if fb.is_nan() {
                return b | F32_QNAN;
            }
            let sign = b & 0x8000_0000;
            if fb == 0.0 || fb.is_subnormal() {
                return sign | 0x7f80_0000;
            }
            let ctl = MX_CTL.get();
            if ctl & MX_SIMDL != 0 {
                // Config::simd_lower: the lowered JIT code's bits
                return match op {
                    FpOp::Rcp if b & 0x7fff_ffff >= crate::simdl::RCP_LIMIT => sign,
                    FpOp::Rcp => crate::simdl::rcp(b),
                    _ if sign != 0 => F32_INDEF,
                    _ if fb.is_infinite() => 0,
                    _ => crate::simdl::rsqrt(b),
                };
            }
            // |b| above 2^126: the reciprocal is a denormal, i.e. zero (at round-to-nearest this is
            // the denormal-result rule below; under a directed RC the JIT decides it on the operand)
            if op == FpOp::Rcp && b & 0x7fff_ffff > 0x7e80_0000 {
                return sign;
            }
            if op == FpOp::Rsqrt && sign != 0 {
                return F32_INDEF;
            }
            // MXCSR.RC rounds the arithmetic as in the JIT (whose FPCR holds it): x86's value is an
            // approximation that RC does not change, and either rounding is well within 1.5 * 2^-12
            let r = if ctl & 0x6000 == 0 {
                if op == FpOp::Rcp {
                    1.0 / fb
                } else {
                    (1.0 / (fb as f64).sqrt()) as f32
                }
            } else {
                let f = fpcr_rmode(ctl);
                if op == FpOp::Rcp {
                    hw::div_sx(1.0, fb, f).0
                } else {
                    let q = hw::sqrt_dx(fb as f64, f).0;
                    hw::d_to_sx(hw::div_dx(1.0, q, f).0, f).0
                }
            };
            return if r.is_subnormal() { sign } else { r.to_bits() };
        }
        FpOp::Min => return if fa < fb { a } else { b },
        FpOp::Max => return if fa > fb { a } else { b },
        FpOp::Sqrt => {
            if fb.is_nan() {
                return b | F32_QNAN;
            }
            let r = arith32(FpOp::Sqrt, fb, fb);
            return if f32::from_bits(r).is_nan() {
                F32_INDEF
            } else {
                r
            };
        }
        _ => {}
    }
    if fa.is_nan() {
        return a | F32_QNAN;
    }
    if fb.is_nan() {
        return b | F32_QNAN;
    }
    let r = arith32(op, fa, fb);
    if f32::from_bits(r).is_nan() {
        F32_INDEF
    } else {
        r
    }
}

fn f64_op(op: FpOp, a: u64, b: u64) -> u64 {
    let (a, b) = (daz64(a), daz64(b));
    match op {
        FpOp::Rcp | FpOp::Rsqrt => {}
        FpOp::Min | FpOp::Max => sse_in64(a, b, true),
        FpOp::Sqrt if b >> 63 != 0 && b << 1 != 0 && !f64::from_bits(b).is_nan() => raise_mx(MX_IE),
        FpOp::Sqrt => sse_in64(b, b, false),
        FpOp::Div if b << 1 == 0 => {
            if a & 0x7ff8_0000_0000_0000 == 0x7ff0_0000_0000_0000 && a & 0x7_ffff_ffff_ffff != 0 {
                raise_mx(MX_IE);
            }
        }
        _ => sse_in64(a, b, false),
    }
    let (fa, fb) = (f64::from_bits(a), f64::from_bits(b));
    match op {
        // no double forms exist (decoded only with no prefix or F3)
        FpOp::Rcp | FpOp::Rsqrt => return F64_INDEF,
        FpOp::Min => return if fa < fb { a } else { b },
        FpOp::Max => return if fa > fb { a } else { b },
        FpOp::Sqrt => {
            if fb.is_nan() {
                return b | F64_QNAN;
            }
            let r = arith64(FpOp::Sqrt, fb, fb);
            return if f64::from_bits(r).is_nan() {
                F64_INDEF
            } else {
                r
            };
        }
        _ => {}
    }
    if fa.is_nan() {
        return a | F64_QNAN;
    }
    if fb.is_nan() {
        return b | F64_QNAN;
    }
    let r = arith64(op, fa, fb);
    if f64::from_bits(r).is_nan() {
        F64_INDEF
    } else {
        r
    }
}

/// An operand of a conversion or compare as a double (exact), a zero under DAZ.
fn cvt_in32(x: u32) -> f64 {
    f32::from_bits(daz32(x)) as f64
}

fn cvt_in64(x: u64) -> f64 {
    f64::from_bits(daz64(x))
}

/// f64 -> integer with x86 semantics: NaN / out of range give the "integer indefinite" value.
/// The rounding of a float -> integer conversion: toward zero for the truncating forms
/// (CVTT*), else MXCSR's RC (0 nearest-even, 1 down, 2 up, 3 toward zero).
fn cvt_mode(c: &CpuState, truncate: bool) -> u32 {
    if truncate { 3 } else { (c.mxcsr >> 13) & 3 }
}

/// `v` converted to a `size`-byte integer, rounded by `mode` ([`cvt_mode`]); NaN and
/// out-of-range values give the integer indefinite (the sign bit only) and IE, inexact ones PE.
fn f_to_int(v: f64, size: u8, mode: u32) -> u64 {
    let r = match mode & 3 {
        0 => v.round_ties_even(),
        1 => v.floor(),
        2 => v.ceil(),
        _ => v.trunc(),
    };
    let ok = match size {
        4 => (-2147483648.0..=2147483647.0).contains(&r),
        _ => (-9223372036854775808.0..9223372036854775808.0).contains(&r),
    };
    if !ok || v.is_nan() {
        raise_mx(MX_IE);
        return if size == 4 {
            0x8000_0000
        } else {
            0x8000_0000_0000_0000
        };
    }
    if r != v {
        raise_mx(MX_PE);
    }
    (r as i64 as u64) & size_mask(size as u64)
}

fn f32_to_f64(a: u32) -> u64 {
    let a = daz32(a);
    let f = f32::from_bits(a);
    if f.is_nan() {
        // keep sign and payload, quiet
        let sign = (a as u64 >> 31) << 63;
        let payload = ((a & 0x003f_ffff) as u64) << 29;
        return sign | 0x7ff8_0000_0000_0000 | payload;
    }
    (f as f64).to_bits()
}

fn f64_to_f32(a: u64) -> u32 {
    let a = daz64(a);
    let f = f64::from_bits(a);
    if f.is_nan() {
        let sign = ((a >> 63) as u32) << 31;
        let payload = ((a >> 29) & 0x003f_ffff) as u32;
        return sign | 0x7fc0_0000 | payload;
    }
    let ctl = MX_CTL.get();
    if ctl == 0 {
        return hw::d_to_s(f).to_bits();
    }
    let fp = fpcr_rmode(ctl);
    let (r, fl) = hw::d_to_sx(f, fp);
    finish(
        4,
        r.to_bits() as u64,
        fl,
        || {
            let s = SCALE32 as f64;
            hw::d_to_sx(f * s, fp).0.abs() < f32::MIN_POSITIVE * SCALE32
        },
        || {
            let m = a & 0xf_ffff_ffff_ffff;
            let m = if a >> 52 & 0x7ff == 0 { m } else { m | 1 << 52 };
            m != 0 && 64 - m.leading_zeros() - m.trailing_zeros() > 24
        },
    ) as u32
}

fn fcmp_pred(pred: u8, lt: bool, eq: bool, unord: bool) -> bool {
    match pred & 7 {
        0 => eq,
        1 => lt,
        2 => lt || eq,
        3 => unord,
        4 => !eq,
        5 => !lt,
        6 => !(lt || eq),
        _ => !unord,
    }
}

/// Execute `i`, located at `cpu.rip`. On a fault `cpu.rip` still points at `i`.
///
/// # Safety
/// See [`step`].
pub unsafe fn exec(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let at = c.rip;
    c.rip = at.wrapping_add(i.len as u64);
    // MXCSR's sticky flags: the SSE float operations below run on the host's FPU, which sets
    // FPSR's cumulative flags as x86 sets MXCSR's (see jit::fpsr_to_mxcsr); collect them. x87
    // operations (own status word) and RCP/RSQRT (no exceptions on x86) must not leak theirs.
    // Comparisons, MIN/MAX and float->integer conversions compute their flags explicitly (the
    // host operations used for them differ from x86's: quiet vs signalling compares, rounding
    // before the range check).
    let fp = fpsr_of(i.op);
    if matches!(fp, Fpsr::Collect | Fpsr::Explicit) && c.fpx != 0 {
        let un = crate::fpx::sse_unmasked(c.mxcsr);
        if un != 0 {
            // SAFETY: `exec`'s contract (see `step`) is `exec_unmasked`'s
            return unsafe { exec_unmasked(c, i, at, un) };
        }
    }
    // FPSR's flags are mxcsr's (see jit::fpsr_from_mxcsr): new ones are this instruction's.
    // Writing FPSR is slow, so only when something must be taken back.
    let before = if fp == Fpsr::None { 0 } else { fpsr_get() };
    X86_FLAGS.set(0);
    MX_CTL.set(c.mxcsr & MX_CTL_BITS | mx_simdl(c));
    // SAFETY: `exec`'s contract (see `step`) is `exec_inner`'s
    let r = unsafe { exec_inner(c, i) };
    if fp != Fpsr::None {
        let after = fpsr_get();
        let mut x = X86_FLAGS.get();
        if fp == Fpsr::Collect && r.is_ok() {
            let f = after & !before;
            x |= (f & 1) as u32 | ((f & 0x1e) as u32) << 1;
        } else if after != before {
            fpsr_set(before);
        }
        if r.is_ok() && fp != Fpsr::Keep {
            c.mxcsr |= x;
        }
    }
    if matches!(i.op, Op::Ldmxcsr | Op::Fxrstor | Op::Xrstor) && r.is_ok() {
        sync_fpsr(c);
    }
    // (ICEBP and INTO are traps: their #DB and #OF are reported with RIP past the instruction)
    if r.is_err() && !matches!(i.op, Op::Icebp | Op::Into) {
        c.rip = at;
    }
    r
}

/// [`exec`] for an SSE float instruction while MXCSR leaves the classes `un` unmasked
/// (`CpuState::fpx` on; audit D4, [`crate::fpx`]). Every operation returns its own flags
/// ([`MX_FORCE`]: FPSR's sticky flags could not show a flag raised again), by the unmasked
/// rules of [`finish`]. When [`crate::fpx::sse_outcome`] says the instruction faults,
/// everything it wrote is taken back (registers, EFLAGS and, for the conversions to MMX
/// registers, the x87 state; VCVTPS2PH tests before it stores), MXCSR gets the flags and the
/// fault is #XM at the instruction.
///
/// # Safety
/// See [`step`].
#[cold]
unsafe fn exec_unmasked(c: &mut CpuState, i: &Inst, at: u64, un: u32) -> Result<(), Fault> {
    let keep = (c.gpr, c.flags, c.xmm, c.ymmh, c.x87, c.x87_cw_sw);
    let before = fpsr_get();
    X86_FLAGS.set(0);
    MX_CTL.set((c.mxcsr & MX_CTL_BITS) | (un & (MX_OE | MX_UE)) | MX_FORCE | mx_simdl(c));
    // SAFETY: `exec_unmasked`'s contract is `exec_inner`'s
    let r = unsafe { exec_inner(c, i) };
    if fpsr_get() != before {
        fpsr_set(before);
    }
    if r.is_err() {
        c.rip = at;
        return r;
    }
    let (set, fault) = crate::fpx::sse_outcome(c.mxcsr, X86_FLAGS.get());
    c.mxcsr |= set;
    sync_fpsr(c);
    if !fault {
        return Ok(());
    }
    (c.gpr, c.flags, c.xmm, c.ymmh, c.x87, c.x87_cw_sw) = keep;
    c.rip = at;
    Err(Fault::SimdFp)
}

/// The instruction being executed by [`exec_unmasked`] has raised an exception that faults:
/// a form with a memory destination must not store.
pub(crate) fn unmasked_fault_pending(c: &CpuState) -> bool {
    MX_CTL.get() & MX_FORCE != 0 && crate::fpx::sse_outcome(c.mxcsr, X86_FLAGS.get()).1
}

/// A WoW64 thread's state while it runs 64-bit code ([`enter_code64`]): its 64-bit stack
/// (R14 there, as Windows keeps it) and the GS base its 32-bit code had.
struct Wow64 {
    /// The mapping (guard page at the bottom); 0 until the first entry.
    map: u64,
    /// The 64-bit stack pointer kept across 32-bit code.
    rsp: u64,
    /// 32-bit code's GS base, given back on the way out.
    gs32: u64,
}

impl Drop for Wow64 {
    fn drop(&mut self) {
        if self.map != 0 {
            // SAFETY: our own mapping, made in [`wow64_stack`]; the thread is exiting.
            unsafe { libc::munmap(self.map as *mut libc::c_void, WOW64_MAP) };
        }
    }
}

/// The 64-bit stack's mapping: 64 KiB and a guard page below it.
const WOW64_MAP: usize = (64 << 10) + 0x4000;

thread_local! {
    static WOW64: std::cell::RefCell<Wow64> = const {
        std::cell::RefCell::new(Wow64 { map: 0, rsp: 0, gs32: 0 })
    };
}

/// This thread's 64-bit stack pointer for WoW64 code entering 64-bit mode: Windows' WoW64
/// keeps it in R14 while 32-bit code runs, and code that enters 64-bit mode by hand ("Heaven's
/// gate": `xchg %r14,%rsp`, ntdll:exception's call_func64) relies on it. The i386 JIT does not
/// keep R8-R15, so it lives here. 64 KiB of host memory above 4 GB with a guard page, made at
/// the first entry (a rare path) and unmapped when the thread exits. None: no memory.
fn wow64_stack() -> Result<u64, Fault> {
    WOW64.with(|w| {
        let mut w = w.borrow_mut();
        if w.map == 0 {
            // SAFETY: a fresh anonymous mapping of our own; its lowest page made inaccessible.
            unsafe {
                let m = libc::mmap(
                    std::ptr::null_mut(),
                    WOW64_MAP,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                if m == libc::MAP_FAILED {
                    return Err(Fault::SoftInt(0xff));
                }
                if libc::mprotect(m, 0x4000, libc::PROT_NONE) != 0 {
                    libc::munmap(m, WOW64_MAP);
                    return Err(Fault::SoftInt(0xff));
                }
                w.map = m as u64;
                w.rsp = m as u64 + WOW64_MAP as u64 - 64;
            }
        }
        Ok(w.rsp)
    })
}

/// A WoW64 thread enters 64-bit code (CS 0x33) with its 64-bit stack `rsp` in R14 and the
/// 64-bit TEB through GS (0x2000 below the 32-bit one, which FS holds).
fn enter_code64(c: &mut CpuState, rsp: u64) {
    WOW64.with(|w| w.borrow_mut().gs32 = c.gs_base);
    c.bits32 = crate::state::WOW_CODE64;
    c.gs_base = c.fs_base.wrapping_sub(0x2000);
    c.gpr[reg::R14] = rsp;
}

/// A WoW64 thread in 64-bit code goes back to 32-bit code: R14 (its 64-bit stack) is kept for
/// the next entry, GS is 32-bit code's again, and the registers keep their low halves only.
/// Also when the thread leaves 64-bit code otherwise (an exception, a context load: the
/// context then is a 32-bit one).
pub fn leave_code64(c: &mut CpuState) {
    if c.bits32 != crate::state::WOW_CODE64 {
        return;
    }
    WOW64.with(|w| {
        let mut w = w.borrow_mut();
        w.rsp = c.gpr[reg::R14];
        c.gs_base = w.gs32;
    });
    c.bits32 = 1;
    for r in c.gpr.iter_mut().take(8) {
        *r &= 0xffff_ffff;
    }
}

/// The code mode a far transfer to `sel` selects: a WoW64 thread ([`CpuState::bits32`] != 0)
/// goes to 32-bit code with CS 0x23 (1) or 64-bit code with 0x33
/// ([`crate::state::WOW_CODE64`]); an x64 thread only to 0x33 (0). None: #GP.
fn far_mode(c: &CpuState, sel: u16) -> Option<u64> {
    match (c.bits32 != 0, sel) {
        (true, 0x23) => Some(1),
        (true, 0x33) => Some(crate::state::WOW_CODE64),
        (false, 0x33) => Some(0),
        _ => None,
    }
}

/// Can segment register `sreg` (ES 0, CS 1, SS 2, DS 3, FS 4, GS 5) be loaded with `sel` in
/// Windows' flat model? The GDT holds 32-bit code (0x20), data/stack (0x28), 64-bit code
/// (0x30) and the TEB segment (0x50), all DPL 3. DS/ES/FS/GS take the null selector or any of
/// them (the RPL does not matter at CPL 3); SS takes a writable data segment (0x28, 0x50)
/// with RPL 3 only (ntdll:exception: `pushl %cs; popl %ss` and `movw $0xbeef,%gs` fault).
fn selector_ok(sreg: u8, sel: u16) -> bool {
    let index = sel & !3;
    if sreg == 2 {
        return sel & 3 == 3 && matches!(index, 0x28 | 0x50);
    }
    index == 0 || matches!(index, 0x20 | 0x28 | 0x30 | 0x50)
}

/// A user-visible descriptor of Windows' x64 GDT, as LAR / LSL / VERR / VERW see it at CPL 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GdtUser {
    /// LAR's result: the descriptor's second dword & 0x00F0FF00 (flags G/D/L/AVL, P, DPL,
    /// S, type).
    pub access: u32,
    /// LSL's result: the byte-granular limit.
    pub limit: u32,
    pub readable: bool,
    pub writable: bool,
}

/// What SGDT, SIDT, SMSW, SLDT and STR read in user mode on Windows 10/11 x64 (WoW64 code
/// runs on the same kernel). Windows leaves CR4.UMIP clear, so they run at CPL 3. The values are
/// those of a kernel debugger's `r gdtr gdtl idtr idtl tr ldtr` there: a GDT limit of 0x57
/// (KGDT64_R3_CMTEB 0x50 is its last selector, as in [`gdt_user`]), an IDT of 256 16-byte
/// gates (limit 0xfff) 0x2fb0 bytes below the GDT, TR 0x40 (KGDT64_SYS_TSS), no LDT, and CR0 =
/// PG | AM | WP | NE | ET | MP | PE. Fixed for the process (on hardware each processor has its own
/// GDT and IDT; one processor's here): bases in the kernel half, so SGDT's 64-bit form points
/// at nothing a guest can map, and below 0xd0000000 in their low 32 bits, the word 32-bit code
/// reads.
pub const GDTR: (u16, u64) = (0x57, 0xffff_f803_6a45_afb0);
/// See [`GDTR`].
pub const IDTR: (u16, u64) = (0xfff, 0xffff_f803_6a45_8000);
/// See [`GDTR`].
pub const CR0: u64 = 0x8005_0033;
/// See [`GDTR`].
pub const LDTR: u16 = 0;
/// See [`GDTR`].
pub const TR: u16 = 0x40;

/// The descriptor a selector names in Windows' x64 GDT (WoW64 processes run on the same GDT),
/// None where LAR/LSL/VERR/VERW fail at CPL 3 (ZF = 0): the null selector, the LDT (TI = 1;
/// Windows x64 gives user code none), the kernel's DPL 0 code/data and the TSS, and anything
/// past them. From the kernel's GDT (`dg` in a kernel debugger on Windows 10/11 x64):
/// KGDT64_R3_CMCODE 0x23: code RE accessed, DPL 3, G, D, limit 4 GB; KGDT64_R3_DATA 0x2b: data
/// RW accessed, DPL 3, G, B, limit 4 GB; KGDT64_R3_CODE 0x33: code RE accessed, DPL 3, L, limit
/// 0; KGDT64_R3_CMTEB 0x53: data RW accessed, DPL 3, B, byte limit 0x3c00. The RPL does not
/// matter: max(CPL 3, RPL) <= DPL 3 for each of them.
pub fn gdt_user(sel: u16) -> Option<GdtUser> {
    if sel & 4 != 0 {
        return None;
    }
    let (access, limit, readable, writable) = match sel & !7 {
        0x20 => (0x00c0_fb00, 0xffff_ffff, true, false),
        0x28 => (0x00c0_f300, 0xffff_ffff, true, true),
        0x30 => (0x0020_fb00, 0, true, false),
        0x50 => (0x0040_f300, 0x3c00, true, true),
        _ => return None,
    };
    Some(GdtUser {
        access,
        limit,
        readable,
        writable,
    })
}

/// Instructions that read, write or raise MXCSR's flags (the JIT's helper syncs FPSR for
/// them).
pub fn touches_mxcsr(op: Op) -> bool {
    matches!(
        op,
        Op::Fp(..)
            | Op::Vx(
                crate::decode::Vx::AddsubPs
                    | crate::decode::Vx::AddsubPd
                    | crate::decode::Vx::HaddPs
                    | crate::decode::Vx::HaddPd
                    | crate::decode::Vx::HsubPs
                    | crate::decode::Vx::HsubPd
            )
            | Op::Ldmxcsr
            | Op::Stmxcsr
            | Op::Fxsave
            | Op::Fxrstor
            | Op::Xsave(_)
            | Op::Xrstor
    ) || is_sse_float(op)
}

/// SSE operations that can raise MXCSR exceptions (besides `Op::Fp` and `Op::Vx`).
fn is_sse_float(op: Op) -> bool {
    matches!(
        op,
        Op::Cvtsi2f(_)
            | Op::Cvtf2si(..)
            | Op::Cvtss2sd
            | Op::Cvtsd2ss
            | Op::Cvtdq2ps
            | Op::Cvtps2dq(_)
            | Op::Cvtpd2dq(_)
            | Op::Cvtps2pd
            | Op::Cvtpd2ps
            | Op::Comi(..)
            | Op::Cmpf(_)
            | Op::Cvtpi(_)
            | Op::Round(_)
            | Op::Dp(_)
            | Op::Fma(..)
            | Op::Cvtph2ps
            | Op::Cvtps2ph
    )
}

/// How [`exec`] treats FPSR for `op`.
fn fpsr_of(op: Op) -> Fpsr {
    match op {
        // x87 arithmetic leaves host flags in FPSR: put back, or a later SSE operation's
        // inexact result found IXC already set and raised no PE (`fbld; addps` in the
        // interpreter: MXCSR 0x1f80 where x86 has 0x1fa0; exec_fuzz)
        Op::X87(_) => Fpsr::Keep,
        Op::Fninit | Op::Fnclex | Op::Fldcw | Op::Fnstcw | Op::Fnstsw => Fpsr::None,
        Op::Fp(FpOp::Rcp | FpOp::Rsqrt, _) => Fpsr::Keep,
        Op::Fp(FpOp::Min | FpOp::Max, _) => Fpsr::Explicit,
        Op::Fp(..) => Fpsr::Collect,
        Op::Vx(
            crate::decode::Vx::AddsubPs
            | crate::decode::Vx::AddsubPd
            | crate::decode::Vx::HaddPs
            | crate::decode::Vx::HaddPd
            | crate::decode::Vx::HsubPs
            | crate::decode::Vx::HsubPd,
        ) => Fpsr::Collect,
        Op::Cvtsi2f(_) | Op::Cvtdq2ps | Op::Cvtsd2ss | Op::Cvtpd2ps => Fpsr::Collect,
        Op::Cvtpi(decode::CvtPi::Pi2Ps) => Fpsr::Collect,
        // SSE4 / AVX / FMA float work (interp::sse4, interp::avx)
        Op::Dp(_) | Op::Fma(..) => Fpsr::Collect,
        Op::Round(_) | Op::Cvtph2ps | Op::Cvtps2ph => Fpsr::Explicit,
        _ if is_sse_float(op) => Fpsr::Explicit,
        _ => Fpsr::None,
    }
}

/// Can `op` raise an SSE float exception (#XM when its class is unmasked, `CpuState::fpx`)?
pub(crate) fn sse_raises(op: Op) -> bool {
    matches!(fpsr_of(op), Fpsr::Collect | Fpsr::Explicit)
}

#[derive(Clone, Copy, PartialEq)]
enum Fpsr {
    /// No float work: FPSR untouched.
    None,
    /// Float work that must not show (x87, RCP/RSQRT): FPSR restored.
    Keep,
    /// The host's flags for the operation, plus the explicit ones.
    Collect,
    /// Only the explicitly computed flags.
    Explicit,
}

/// MXCSR flag bits.
const MX_IE: u32 = 1;
const MX_DE: u32 = 2;
const MX_PE: u32 = 0x20;

thread_local! {
    /// MXCSR flags the current instruction raised that the host FPU does not compute (SNaN
    /// operands, denormal operands, signalling compares, conversions).
    static X86_FLAGS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// MXCSR's controls for the SSE instruction being executed (RC bits 13-14, FTZ bit 15, DAZ
    /// bit 6: `c.mxcsr & MX_CTL_BITS`), set by [`exec`]: the float helpers below have no state.
    static MX_CTL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

const MX_CTL_BITS: u32 = 0xe040;

fn daz_on() -> bool {
    MX_CTL.get() & MX_DAZ != 0
}

fn raise_mx(bits: u32) {
    X86_FLAGS.set(X86_FLAGS.get() | bits);
}

/// Operand checks done before an SSE operation computes, per lane (x86 order, SDM vol. 1
/// 4.9.2: an invalid operand, i.e. an SNaN or, for signalling operations, any NaN, raises IE;
/// a QNaN operand takes precedence over DE; otherwise a denormal raises DE). Compares follow
/// the same order for every predicate: Rosetta also raises DE beside a NaN in CMP's ORD/UNORD
/// and some VCMP predicates (an oracle exception in tests/exec_fuzz.rs and
/// tests/mxcsr_ops.rs), real x86 does not. Under MXCSR.DAZ denormal operands are zeros and
/// raise no DE (SDM vol. 1 10.2.3.4).
pub(crate) fn sse_in32(a: u32, b: u32, signal: bool) {
    let nan = |v: u32| v & 0x7f80_0000 == 0x7f80_0000 && v & 0x7f_ffff != 0;
    let snan = |v: u32| nan(v) && v & 0x40_0000 == 0;
    let den = |v: u32| v & 0x7f80_0000 == 0 && v & 0x7f_ffff != 0;
    if snan(a) || snan(b) || (signal && (nan(a) || nan(b))) {
        raise_mx(MX_IE);
    } else if nan(a) || nan(b) {
    } else if (den(a) || den(b)) && !daz_on() {
        raise_mx(MX_DE);
    }
}

pub(crate) fn sse_in64(a: u64, b: u64, signal: bool) {
    let nan =
        |v: u64| v & 0x7ff0_0000_0000_0000 == 0x7ff0_0000_0000_0000 && v & 0xf_ffff_ffff_ffff != 0;
    let snan = |v: u64| nan(v) && v & 0x8_0000_0000_0000 == 0;
    let den = |v: u64| v & 0x7ff0_0000_0000_0000 == 0 && v & 0xf_ffff_ffff_ffff != 0;
    if snan(a) || snan(b) || (signal && (nan(a) || nan(b))) {
        raise_mx(MX_IE);
    } else if nan(a) || nan(b) {
    } else if (den(a) || den(b)) && !daz_on() {
        raise_mx(MX_DE);
    }
}

fn fpsr_get() -> u64 {
    let v: u64;
    // SAFETY: reads this thread's FPSR.
    unsafe { std::arch::asm!("mrs {o}, fpsr", o = out(reg) v) };
    v
}

fn fpsr_set(v: u64) {
    // SAFETY: FPSR is this thread's status register; writing it has no other effect.
    unsafe { std::arch::asm!("msr fpsr, {n}", n = in(reg) v) };
}

fn fpcr_get() -> u64 {
    let v: u64;
    // SAFETY: reads this thread's FPCR.
    unsafe { std::arch::asm!("mrs {o}, fpcr", o = out(reg) v) };
    v
}

/// AFPCR (Apple's s3_6_c15_c2_5): only where [`crate::jit::afpcr`] holds (a compatibility-mode
/// guest thread; elsewhere the access is undefined).
fn afpcr_get() -> u64 {
    let v: u64;
    // SAFETY: reads this thread's AFPCR; callers check crate::jit::afpcr first.
    unsafe { std::arch::asm!("mrs {v}, s3_6_c15_c2_5", v = out(reg) v, options(nomem, nostack)) };
    v
}

fn afpcr_set(v: u64) {
    // SAFETY: writes this thread's AFPCR (DAZ and FTZ only); callers check crate::jit::afpcr.
    unsafe { std::arch::asm!("msr s3_6_c15_c2_5, {v}", v = in(reg) v, options(nomem, nostack)) };
}

fn fpcr_set(v: u64) {
    // SAFETY: FPCR is this thread's control register; the callers below write the controls
    // native code is meant to run under, or the host default.
    unsafe { std::arch::asm!("msr fpcr, {n}", n = in(reg) v) };
}

/// FPCR's RMode (bits 22..23), FZ (bit 24) and FZ16 (bit 19): the MXCSR controls an x64
/// program shares with native ARM64EC code, by the mapping the engine's native side uses (Wine
/// ntdll/unwind.h `mxcsr_to_fpcsr` / `fpcsr_to_mxcsr`: RMode is RC with its two bits swapped,
/// FZ is FTZ, FZ16 is DAZ). The masks (the trap enables) are not shared here: x86-emulator.md
/// 10.15 item 3.
pub const FPCR_CTL: u64 = 7 << 22 | 1 << 19;

/// The [`FPCR_CTL`] bits of `mxcsr` (Wine's `mxcsr_to_fpcsr`, those three controls).
pub fn fpcr_ctl_of(mxcsr: u32) -> u64 {
    let rc = ((mxcsr >> 13) & 3) as u64;
    ((rc & 1) << 1 | rc >> 1) << 22
        | ((mxcsr & 0x8000 != 0) as u64) << 24
        | ((mxcsr & 0x40 != 0) as u64) << 19
}

/// `mxcsr` after native code that was entered under FPCR `given` came back with `fpcr` (audit
/// A2: `_controlfp`, `fesetround` in an ARM64EC CRT): each of RMode, FZ and FZ16 the callee
/// changed becomes MXCSR's RC, FTZ or DAZ (Wine's `fpcsr_to_mxcsr`); one it left alone keeps
/// MXCSR's own bits. Taking only what changed matters where `given` is not MXCSR's exact
/// image: generated code runs under FZ for DAZ alone too (jit::fpcr_stub). The masks and
/// flags are not touched. The stub that takes an inline call's return does the same
/// (jit::build_stubs, resume).
pub fn mxcsr_with_fpcr_ctl(mxcsr: u32, given: u64, fpcr: u64) -> u32 {
    let d = given ^ fpcr;
    let mut m = mxcsr;
    if d & (3 << 22) != 0 {
        let rmode = (fpcr >> 22) as u32 & 3;
        m = (m & !0x6000) | ((rmode & 1) << 1 | rmode >> 1) << 13;
    }
    if d & (1 << 24) != 0 {
        m = (m & !0x8000) | ((fpcr >> 24) as u32 & 1) << 15;
    }
    if d & (1 << 19) != 0 {
        m = (m & !0x40) | ((fpcr >> 19) as u32 & 1) << 6;
    }
    m
}

/// Entering the emulator from native code with `jit::Config::native_fpcr` (the dispatcher's
/// path; inline calls return through the resume stub): `fold` takes what native code did to
/// FPCR's controls into `c.mxcsr` ([`mxcsr_with_fpcr_ctl`] against [`CpuState::fpcr_given`];
/// not after a context load, whose MXCSR is the guest's), and FPCR goes back to the host
/// default the emulator's own code runs under. Returns whether MXCSR changed.
///
/// Native code that set MXCSR through the hooked setter (`_controlfp`, `fesetround` in the
/// engine: pe/xtajit64.c) left [`crate::state::FPCR_GIVEN_STALE`] as the word: MXCSR is the
/// truth then and FPCR, which the setter does not write, is not folded into it. The word is
/// the FPCR written here, 0, so a run started from inside this one (a special user APC served
/// from a deferred suspension) finds the host default as what native code was given.
pub fn fpcr_enter(c: &mut CpuState, fold: bool) -> bool {
    let f = fpcr_get();
    let m = if fold && !c.fpcr_given_stale() {
        mxcsr_with_fpcr_ctl(c.mxcsr, c.fpcr_given(), f)
    } else {
        c.mxcsr
    };
    if f != 0 {
        fpcr_set(0);
    }
    if crate::jit::afpcr() && afpcr_get() != 0 {
        afpcr_set(0);
    }
    c.set_fpcr_given(0);
    std::mem::replace(&mut c.mxcsr, m) != m
}

/// Leaving the emulator for native code with `jit::Config::native_fpcr`: FPCR carries
/// MXCSR's controls ([`fpcr_ctl_of`]; no trap enable), so the callee computes under them, an
/// ARM64EC CRT reads them back as the program's MXCSR, and [`fpcr_enter`] or the resume stub
/// can tell what it changed.
pub fn fpcr_leave(c: &mut CpuState) {
    let want = fpcr_ctl_of(c.mxcsr);
    if fpcr_get() != want {
        fpcr_set(want);
    }
    if crate::jit::afpcr() {
        let a = (c.mxcsr >> 6 & 1 | (c.mxcsr >> 15 & 1) << 1) as u64;
        if afpcr_get() != a {
            afpcr_set(a);
        }
    }
    c.set_fpcr_given(want);
}

/// `c.mxcsr`'s IE/ZE/OE/UE/PE = FPSR's (DE and the control bits kept): after native code
/// ran, which reads and writes MXCSR's flags as FPSR (ARM64EC `_clearfp`, `fesetexceptflag`).
pub fn mxcsr_from_fpsr(c: &mut CpuState) {
    let f = fpsr_get();
    c.mxcsr = (c.mxcsr & !0x3d) | (f & 1) as u32 | ((f & 0x1e) as u32) << 1;
}

/// FPSR's flags = `c.mxcsr`'s (after LDMXCSR / FXRSTOR, and when interpretation starts).
pub fn sync_fpsr(c: &CpuState) {
    let m = c.mxcsr as u64;
    let want = (m & 1) | ((m >> 1) & 0x1e);
    let cur = fpsr_get();
    if cur & 0x1f != want {
        fpsr_set((cur & !0x1f) | want);
    }
}

unsafe fn exec_inner(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    if i.vex != 0 {
        // SAFETY: the same contract as this fn (see `step`)
        return unsafe { avx::exec(c, i) };
    }
    let s = i.size;
    let sz = s as u64;
    let m = size_mask(sz);
    let [d, src, third] = i.ops;
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match i.op {
            Op::Mov => {
                let v = get(c, &src, s);
                set(c, &d, s, v);
            }
            Op::Movzx => {
                let ss = match src {
                    Operand::Gpr { size, .. } => size,
                    Operand::Mem(mm) => mm.size,
                    _ => 1,
                };
                let v = get(c, &src, ss);
                set(c, &d, s, v);
            }
            Op::Movsx => {
                let ss = match src {
                    Operand::Gpr { size, .. } => size,
                    Operand::Mem(mm) => mm.size,
                    _ => 1,
                };
                let v = sext(get(c, &src, ss), ss as u64);
                set(c, &d, s, v);
            }
            Op::Movsxd => {
                let v = sext(get(c, &src, 4), 4);
                set(c, &d, 8, v);
            }
            Op::Lea => {
                let Operand::Mem(mm) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                let mut a = ea(
                    c,
                    &Mem {
                        seg: Seg::None,
                        ..mm
                    },
                );
                if mm.addr32 {
                    a = a as u32 as u64;
                }
                set(c, &d, s, a);
            }
            Op::Xchg => {
                let b = get(c, &src, s);
                if let Operand::Mem(mm) = d {
                    let a = ea(c, &mm);
                    let (old, _) = mem::rmw(a, s, |_| b);
                    set(c, &src, s, old);
                } else {
                    let a = get(c, &d, s);
                    set(c, &d, s, b);
                    set(c, &src, s, a);
                }
            }
            Op::Bswap => {
                let v = get(c, &d, s);
                let r = match s {
                    8 => v.swap_bytes(),
                    4 => (v as u32).swap_bytes() as u64,
                    _ => 0, // 16-bit BSWAP is undefined; hardware gives 0
                };
                set(c, &d, s, r);
            }
            Op::Cmov => {
                let v = get(c, &src, s);
                if c.flags.cond(i.cc) {
                    set(c, &d, s, v);
                } else if s == 4 {
                    let cur = get(c, &d, 4);
                    set(c, &d, 4, cur);
                }
            }
            Op::Setcc => {
                let v = c.flags.cond(i.cc) as u64;
                set(c, &d, 1, v);
            }
            Op::Push => {
                let v = get(c, &d, s);
                let v = if let Operand::Imm(x) = d { x as u64 } else { v };
                push(c, s, v);
            }
            Op::Pop => {
                if let Operand::Mem(m) = d {
                    // POP m: the address uses RSP after the pop, but RSP changes only once the
                    // store is done, so a faulting store leaves RSP as it was (the instruction
                    // restarts; ntdll:exception's `popq (%rax)` handler skips it and RETs)
                    let v = mem::read(c.gpr[reg::RSP], s);
                    let after = c.gpr[reg::RSP].wrapping_add(sz);
                    let mut m2 = m;
                    if m2.base == reg::RSP as u8 {
                        m2.disp = m2.disp.wrapping_add(sz as i64);
                    }
                    mem::write(ea(c, &m2), s, v);
                    c.gpr[reg::RSP] = after;
                } else {
                    let v = pop(c, s);
                    set(c, &d, s, v);
                }
            }
            Op::Leave => {
                c.gpr[reg::RSP] = c.gpr[reg::RBP];
                let v = pop(c, s);
                gpr_set(c, reg::RBP as u8, s, v);
            }
            Op::Cbw => {
                let h = s / 2;
                let v = sext(gpr_get(c, 0, h), h as u64);
                gpr_set(c, 0, s, v);
            }
            Op::Cwd => {
                let v = gpr_get(c, 0, s);
                let hi = if sext(v, sz) as i64 >= 0 && v & (1 << (sz * 8 - 1)) == 0 {
                    0
                } else {
                    m
                };
                gpr_set(c, reg::RDX as u8, s, hi);
            }
            Op::Add | Op::Or | Op::Adc | Op::Sbb | Op::And | Op::Sub | Op::Xor => {
                let b = get(c, &src, s);
                let cin = c.flags.cf() as u64;
                let f = |a: u64| match i.op {
                    Op::Add => a.wrapping_add(b),
                    Op::Or => a | b,
                    Op::Adc => a.wrapping_add(b).wrapping_add(cin),
                    Op::Sbb => a.wrapping_sub(b).wrapping_sub(cin),
                    Op::And => a & b,
                    Op::Sub => a.wrapping_sub(b),
                    _ => a ^ b,
                };
                let (a, r) = rmw(c, &d, s, i.lock, f);
                let kind = match i.op {
                    Op::Add => flags::ADD,
                    Op::Adc => flags::ADC,
                    Op::Sbb => flags::SBB,
                    Op::Sub => flags::SUB,
                    _ => flags::LOGIC,
                };
                c.flags.set(kind, sz, r, a, b);
            }
            Op::Cmp => {
                let a = get(c, &d, s);
                let b = get(c, &src, s);
                c.flags.set(flags::SUB, sz, a.wrapping_sub(b), a, b);
            }
            Op::Test => {
                let a = get(c, &d, s);
                let b = get(c, &src, s);
                c.flags.set(flags::LOGIC, sz, a & b, a, b);
            }
            Op::Inc | Op::Dec => {
                let dec = i.op == Op::Dec;
                let (a, r) = rmw(c, &d, s, i.lock, |a| {
                    if dec {
                        a.wrapping_sub(1)
                    } else {
                        a.wrapping_add(1)
                    }
                });
                c.flags.set_incdec(dec, sz, r, a);
            }
            Op::Neg => {
                let (a, r) = rmw(c, &d, s, i.lock, |a| 0u64.wrapping_sub(a));
                c.flags.set(flags::SUB, sz, r, 0, a);
            }
            Op::Not => {
                rmw(c, &d, s, i.lock, |a| !a);
            }
            Op::Mul | Op::Imul1 => {
                let b = get(c, &d, s);
                let signed = i.op == Op::Imul1;
                let a = gpr_get(c, 0, s);
                let (lo, hi, overflow) = if signed {
                    let p = (sext(a, sz) as i64 as i128) * (sext(b, sz) as i64 as i128);
                    let lo = p as u64 & m;
                    let hi = (p >> (sz * 8)) as u64 & m;
                    (lo, hi, p != sext(lo, sz) as i64 as i128)
                } else {
                    let p = (a as u128) * (b as u128);
                    let lo = p as u64 & m;
                    let hi = (p >> (sz * 8)) as u64 & m;
                    (lo, hi, hi != 0)
                };
                if s == 1 {
                    gpr_set(c, 0, 2, lo | hi << 8);
                } else {
                    gpr_set(c, 0, s, lo);
                    gpr_set(c, reg::RDX as u8, s, hi);
                }
                c.flags.set_mul(sz, lo, overflow);
            }
            Op::Imul => {
                let (a, b) = if third == Operand::None {
                    (get(c, &d, s), get(c, &src, s))
                } else {
                    (get(c, &src, s), get(c, &third, s))
                };
                let p = (sext(a, sz) as i64 as i128) * (sext(b, sz) as i64 as i128);
                let lo = p as u64 & m;
                set(c, &d, s, lo);
                c.flags.set_imul(sz, a, b);
            }
            Op::Div | Op::Idiv => {
                let b = get(c, &d, s);
                if b == 0 {
                    return Err(Fault::DivideError);
                }
                let (lo, hi) = if s == 1 {
                    (gpr_get(c, 0, 1), (c.gpr[0] >> 8) & 0xff)
                } else {
                    (gpr_get(c, 0, s), gpr_get(c, reg::RDX as u8, s))
                };
                let bits = sz * 8;
                let (q, r) = if i.op == Op::Div {
                    let n = ((hi as u128) << bits) | lo as u128;
                    let q = n / b as u128;
                    if q > m as u128 {
                        return Err(Fault::DivideError);
                    }
                    (q as u64, (n % b as u128) as u64)
                } else {
                    let n = (((hi as u128) << bits) | lo as u128) as i128;
                    // sign-extend the 2*bits-wide dividend
                    let n = (n << (128 - 2 * bits)) >> (128 - 2 * bits);
                    let dv = sext(b, sz) as i64 as i128;
                    let q = n.checked_div(dv).ok_or(Fault::DivideError)?;
                    let lim = 1i128 << (bits - 1);
                    if q >= lim || q < -lim {
                        return Err(Fault::DivideError);
                    }
                    (q as u64 & m, (n % dv) as u64 & m)
                };
                if s == 1 {
                    gpr_set(c, 0, 2, q | r << 8);
                } else {
                    gpr_set(c, 0, s, q);
                    gpr_set(c, reg::RDX as u8, s, r);
                }
            }
            Op::Shl | Op::Shr | Op::Sar | Op::Rol | Op::Ror | Op::Rcl | Op::Rcr => {
                let cmask = if s == 8 { 63 } else { 31 };
                let cnt = get(c, &src, 1) & cmask;
                let a = get(c, &d, s);
                if cnt == 0 {
                    // Flags are untouched, but a 32-bit register is still written (zero-extended).
                    if let (4, Operand::Gpr { .. }) = (s, d) {
                        set(c, &d, 4, a);
                    }
                    return Ok(());
                }
                let bits = sz * 8;
                // the flags after the store: a memory destination's store can fault, and the
                // instruction is then run again from the flags of that moment (a guest handler
                // that continues, smc_fault's SMC_STEP), whose CF is RCL's and RCR's input
                let mut f = c.flags;
                let r = shift(&mut f, i.op, sz, a, cnt, bits);
                set(c, &d, s, r);
                c.flags = f;
            }
            Op::Shld | Op::Shrd => {
                let cmask = if s == 8 { 63 } else { 31 };
                let cnt = get(c, &third, 1) & cmask;
                let a = get(c, &d, s);
                if cnt == 0 {
                    if let (4, Operand::Gpr { .. }) = (s, d) {
                        set(c, &d, 4, a);
                    }
                    return Ok(());
                }
                let b = get(c, &src, s);
                let bits = sz * 8;
                let wide = if i.op == Op::Shld {
                    // (a:b) << cnt, take the high part
                    let v = ((a as u128) << bits) | b as u128;
                    let v = if cnt < 2 * bits { v << cnt } else { 0 };
                    ((v >> bits) as u64) & m
                } else {
                    let v = ((b as u128) << bits) | a as u128;
                    ((v >> cnt) as u64) & m
                };
                // (the flags after the store, which can fault: as the shifts above)
                let mut f = c.flags;
                if i.op == Op::Shld {
                    f.set(flags::SHL, sz, wide, a, cnt);
                } else {
                    let cf = cnt <= bits && (a >> (cnt - 1)) & 1 != 0;
                    let sb = 1u64 << (bits - 1);
                    let of = (wide ^ a) & sb != 0;
                    f.set(flags::LOGIC, sz, wide, 0, 0);
                    let mut w = f.rflags() & !(fl::CF | fl::OF);
                    w |= cf as u64 | (of as u64) << 11;
                    f.set_rflags(w);
                }
                set(c, &d, s, wide);
                c.flags = f;
            }
            Op::Bt | Op::Bts | Op::Btr | Op::Btc => {
                let bits = sz * 8;
                let (target, bit) = match (d, src) {
                    (Operand::Mem(mm), Operand::Gpr { .. }) => {
                        let off = sext(get(c, &src, s), sz) as i64;
                        let a = ea(c, &mm)
                            .wrapping_add(((off >> bits.trailing_zeros()) * (sz as i64)) as u64);
                        let mm2 = Mem {
                            base: NO_REG,
                            index: NO_REG,
                            scale: 0,
                            disp: a as i64,
                            seg: Seg::None,
                            ..mm
                        };
                        (Operand::Mem(mm2), (off as u64) & (bits - 1))
                    }
                    _ => (d, get(c, &src, s) & (bits - 1)),
                };
                let old_bit = |v: u64| (v >> bit) & 1;
                let cf = if i.op == Op::Bt {
                    old_bit(get(c, &target, s))
                } else {
                    let (old, _) = rmw(c, &target, s, i.lock, |v| match i.op {
                        Op::Bts => v | 1 << bit,
                        Op::Btr => v & !(1 << bit),
                        _ => v ^ (1 << bit),
                    });
                    old_bit(old)
                };
                c.flags.set_bits(fl::CF, cf);
            }
            Op::Bsf | Op::Bsr => {
                let v = get(c, &src, s);
                if v == 0 {
                    c.flags.set_bits(fl::ZF, fl::ZF);
                } else {
                    let r = if i.op == Op::Bsf {
                        v.trailing_zeros() as u64
                    } else {
                        63 - v.leading_zeros() as u64
                    };
                    set(c, &d, s, r);
                    c.flags.set_bits(fl::ZF, 0);
                }
            }
            Op::Tzcnt | Op::Lzcnt => {
                let v = get(c, &src, s);
                let bits = sz * 8;
                let r = if i.op == Op::Tzcnt {
                    if v == 0 {
                        bits
                    } else {
                        v.trailing_zeros() as u64
                    }
                } else {
                    (v.leading_zeros() as u64) - (64 - bits)
                };
                set(c, &d, s, r);
                let f = ((v == 0) as u64 * fl::CF) | ((r == 0) as u64 * fl::ZF);
                c.flags.set_bits(fl::CF | fl::ZF, f);
            }
            Op::Popcnt => {
                let v = get(c, &src, s);
                set(c, &d, s, v.count_ones() as u64);
                c.flags.set_bits(fl::ARITH, if v == 0 { fl::ZF } else { 0 });
            }
            Op::Cmpxchg => {
                let acc = gpr_get(c, 0, s);
                let new = get(c, &src, s);
                let old = match (i.lock, d) {
                    (true, Operand::Mem(mm)) => mem::cas(ea(c, &mm), s, acc, new),
                    _ => {
                        let old = get(c, &d, s);
                        // The destination is always written (a 32-bit register is
                        // zero-extended even when the comparison fails).
                        set(c, &d, s, if old == acc { new } else { old });
                        old
                    }
                };
                c.flags.set(flags::SUB, sz, acc.wrapping_sub(old), acc, old);
                if old != acc {
                    gpr_set(c, 0, s, old);
                }
            }
            Op::Cmpxchg8b16 => {
                let Operand::Mem(mm) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = ea(c, &mm);
                let zf = if s == 16 {
                    if !a.is_multiple_of(16) {
                        return Err(Fault::GeneralProtection);
                    }
                    let exp = [c.gpr[0], c.gpr[2]];
                    let old = mem::cas128(a, exp, [c.gpr[3], c.gpr[1]]);
                    if old != exp {
                        c.gpr[0] = old[0];
                        c.gpr[2] = old[1];
                    }
                    old == exp
                } else {
                    let exp = (c.gpr[2] & 0xffff_ffff) << 32 | (c.gpr[0] & 0xffff_ffff);
                    let new = (c.gpr[1] & 0xffff_ffff) << 32 | (c.gpr[3] & 0xffff_ffff);
                    let old = mem::cas(a, 8, exp, new);
                    if old != exp {
                        c.gpr[0] = old & 0xffff_ffff;
                        c.gpr[2] = old >> 32;
                    }
                    old == exp
                };
                c.flags.set_bits(fl::ZF, if zf { fl::ZF } else { 0 });
            }
            Op::Xadd => {
                let b = get(c, &src, s);
                let (a, r) = rmw(c, &d, s, i.lock, |a| a.wrapping_add(b));
                set(c, &src, s, a);
                if let Operand::Gpr { .. } = d {
                    set(c, &d, s, r); // when both are the same register the sum wins
                }
                c.flags.set(flags::ADD, sz, r, a, b);
            }
            Op::Clc => c.flags.set_bits(fl::CF, 0),
            Op::Stc => c.flags.set_bits(fl::CF, fl::CF),
            Op::Cmc => {
                let cf = c.flags.cf();
                c.flags.set_bits(fl::CF, (!cf) as u64);
            }
            Op::Cld => c.flags.rflags &= !fl::DF,
            Op::Std => c.flags.rflags |= fl::DF,
            Op::Lahf => {
                let f = c.flags.rflags() & (fl::SF | fl::ZF | fl::AF | fl::PF | fl::CF) | 2;
                c.gpr[0] = (c.gpr[0] & !0xff00) | (f << 8);
            }
            Op::Sahf => {
                let ah = (c.gpr[0] >> 8) & 0xff;
                c.flags
                    .set_bits(fl::SF | fl::ZF | fl::AF | fl::PF | fl::CF, ah);
            }
            Op::Pushf => {
                let f = c.rflags();
                push(c, s, f);
            }
            Op::Popf => {
                let v = pop(c, s);
                // AC and ID are writable (the classic CPUID-presence test toggles ID), and TF
                // (anti-debugging code single-steps itself through its own handler)
                let w = fl::ARITH | fl::DF | fl::TF | if s >= 4 { fl::AC | fl::ID } else { 0 };
                let keep = c.flags.rflags() & !w;
                c.flags.set_rflags(keep | (v & w));
                if v & fl::TF != 0 {
                    // the next block entry leaves generated code; the run loop then steps the
                    // instruction after this one and traps (POPF ends its block)
                    CpuState::kick(c as *mut CpuState);
                }
            }
            Op::Xlat => {
                let Operand::Mem(mm) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                // (AL joins the offset: 32-bit addressing wraps it before a segment base is
                // added, as for any memory operand)
                let m2 = Mem {
                    disp: mm.disp.wrapping_add((c.gpr[0] & 0xff) as i64),
                    ..mm
                };
                let v = mem::read(ea(c, &m2), 1);
                c.gpr[0] = (c.gpr[0] & !0xff) | v;
            }
            Op::Enter => {
                let (Operand::Imm(size), Operand::Imm(level)) = (d, src) else {
                    return Err(Fault::InvalidOpcode);
                };
                let level = (level & 31) as u64;
                let w = s as u64;
                let rbp = gpr_get(c, reg::RBP as u8, s);
                push(c, s, rbp);
                let frame = gpr_get(c, reg::RSP as u8, s);
                if level > 0 {
                    let mut bp = rbp;
                    for _ in 1..level {
                        bp = bp.wrapping_sub(w);
                        let v = mem::read(if s == 4 { bp as u32 as u64 } else { bp }, s);
                        push(c, s, v);
                    }
                    push(c, s, frame);
                }
                gpr_set(c, reg::RBP as u8, s, frame);
                let sp = c.gpr[reg::RSP].wrapping_sub(size as u64 & 0xffff);
                c.gpr[reg::RSP] = if s == 4 { sp as u32 as u64 } else { sp };
            }
            Op::Pusha => {
                let sp = gpr_get(c, reg::RSP as u8, s);
                for r in 0..8u8 {
                    let v = if r == reg::RSP as u8 {
                        sp
                    } else {
                        gpr_get(c, r, s)
                    };
                    push(c, s, v);
                }
            }
            Op::Popa => {
                for r in (0..8u8).rev() {
                    let v = pop(c, s);
                    if r != reg::RSP as u8 {
                        gpr_set(c, r, s, v);
                    }
                }
            }
            Op::Daa | Op::Das | Op::Aaa | Op::Aas | Op::Aam | Op::Aad => bcd(c, i)?,
            Op::Jcc => {
                if c.flags.cond(i.cc) {
                    c.rip = i.target;
                }
            }
            Op::Jmp => c.rip = i.target,
            Op::JmpInd => c.rip = get(c, &d, s),
            Op::Call => {
                let ret = c.rip;
                push(c, s, ret);
                c.rip = i.target;
            }
            Op::CallInd => {
                let t = get(c, &d, s);
                let ret = c.rip;
                push(c, s, ret);
                c.rip = t;
            }
            Op::Ret => {
                let t = pop(c, s);
                if let Operand::Imm(n) = d {
                    c.gpr[reg::RSP] = c.gpr[reg::RSP].wrapping_add(n as u64);
                }
                c.rip = t;
            }
            Op::Loop | Op::Loope | Op::Loopne => {
                let cx = gpr_get(c, 1, s).wrapping_sub(1) & size_mask(sz);
                gpr_set(c, 1, s, cx);
                let take = cx != 0
                    && match i.op {
                        Op::Loope => c.flags.zf(),
                        Op::Loopne => !c.flags.zf(),
                        _ => true,
                    };
                if take {
                    c.rip = i.target;
                }
            }
            Op::Jrcxz => {
                if gpr_get(c, 1, s) == 0 {
                    c.rip = i.target;
                }
            }
            Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas => string_op(c, i),
            Op::Nop | Op::Pause | Op::Fence => {}
            Op::Fwait => {
                if c.fpx != 0 && crate::fpx::x87_pending(c.x87_cw_sw) {
                    return Err(Fault::X87Fp);
                }
            }
            // caches are coherent; a line of a page whose writes no longer fault (smc::given_up)
            // is noted for the JIT's run loop, which drops its translations before the next
            // instruction (jit::FLUSH_LINE)
            Op::Clflush => {
                if let Operand::Mem(m) = d {
                    let a = ea(c, &m);
                    if crate::jit::smc::given_up(a) {
                        crate::jit::FLUSH_LINE.set(a & !63);
                    }
                }
            }
            Op::Int3 => return Err(Fault::Breakpoint),
            Op::Salc => {
                let v = if c.flags.cf() { 0xff } else { 0 };
                gpr_set(c, 0, 1, v);
            }
            Op::Into => {
                if c.flags.of() {
                    return Err(Fault::Overflow);
                }
            }
            Op::Bound => {
                let Operand::Mem(mm) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                // (the upper bound's address wraps with the address size, as the lower one's)
                let upper = Operand::Mem(Mem {
                    disp: mm.disp.wrapping_add(sz as i64),
                    ..mm
                });
                let lo = sext(get(c, &src, s), sz) as i64;
                let hi = sext(get(c, &upper, s), sz) as i64;
                let v = sext(get(c, &d, s), sz) as i64;
                if v < lo || v > hi {
                    return Err(Fault::BoundRange);
                }
            }
            Op::Int => {
                let Operand::Imm(n) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                return Err(Fault::SoftInt(n as u8));
            }
            Op::Ud2 => return Err(Fault::InvalidOpcode),
            Op::Hlt => return Err(Fault::GeneralProtection),
            Op::Retf | Op::FarJmp | Op::FarCall => {
                let sz = s as u64;
                // the target (offset, selector), read before anything changes (a fault restarts)
                let (off, sel) = match (i.op, d, src) {
                    (Op::Retf, _, _) => {
                        let sp = c.gpr[reg::RSP];
                        (mem::read(sp, s), mem::read(sp.wrapping_add(sz), 2) as u16)
                    }
                    (_, Operand::Imm(o), Operand::Imm(sel)) => (o as u64, sel as u16),
                    (_, Operand::Mem(m), _) => {
                        let a = ea(c, &m);
                        (mem::read(a, s), mem::read(a.wrapping_add(sz), 2) as u16)
                    }
                    _ => return Err(Fault::InvalidOpcode),
                };
                let mode = far_mode(c, sel).ok_or(Fault::SoftInt(0xff))?;
                // everything that can fail before anything changes (the instruction restarts):
                // the 64-bit stack a WoW64 thread enters with, the far CALL's two stack slots
                let entering64 = c.bits32 == 1 && mode == crate::state::WOW_CODE64;
                let stack64 = if entering64 {
                    Some(wow64_stack()?)
                } else {
                    None
                };
                match i.op {
                    Op::Retf => {
                        let Operand::Imm(n) = d else {
                            return Err(Fault::InvalidOpcode);
                        };
                        c.gpr[reg::RSP] = c.gpr[reg::RSP].wrapping_add(2 * sz + n as u64);
                    }
                    Op::FarCall => {
                        let cs = if c.bits32 == 1 { 0x23 } else { 0x33 };
                        let sp = c.gpr[reg::RSP].wrapping_sub(2 * sz);
                        // the lower slot first: a stack still growing faults there first
                        mem::write(sp, s, c.rip);
                        mem::write(sp.wrapping_add(sz), s, cs);
                        c.gpr[reg::RSP] = sp;
                    }
                    _ => {}
                }
                if c.bits32 != 0 {
                    if let Some(sp) = stack64 {
                        enter_code64(c, sp);
                    } else if c.bits32 == crate::state::WOW_CODE64 && mode == 1 {
                        leave_code64(c);
                    }
                }
                c.rip = if mode == 1 { off & 0xffff_ffff } else { off };
                if c.bits32 == 1 {
                    c.gpr[reg::RSP] &= 0xffff_ffff;
                }
            }
            Op::LoadSeg => {
                let sel = get(c, &d, 2) as u16;
                let (Operand::Imm(sreg), Operand::Imm(pop)) = (src, third) else {
                    return Err(Fault::InvalidOpcode);
                };
                if !selector_ok(sreg as u8, sel) {
                    // #GP(selector): Windows reports an access violation at ~0 (as for
                    // `int $0xff`; the SoftInt mapping, x86-emulator.md 10.17)
                    return Err(Fault::SoftInt(0xff));
                }
                let sp = c.gpr[reg::RSP].wrapping_add(pop as u64);
                c.gpr[reg::RSP] = if c.bits32 == 1 { sp & 0xffff_ffff } else { sp };
            }
            Op::Syscall => return Err(Fault::Syscall),
            Op::Cpuid => cpuid(c),
            Op::Fninit => crate::x87::finit(c),
            Op::Fnclex => c.x87_cw_sw &= 0x7f00_ffff,
            Op::Fldcw => {
                // (a waiting instruction: a pending exception is taken before the load; the new
                // masks then decide ES and B, measured in hw-mf-amd-epyc.txt)
                if c.fpx != 0 && crate::fpx::x87_pending(c.x87_cw_sw) {
                    return Err(Fault::X87Fp);
                }
                c.x87_cw_sw = (c.x87_cw_sw & 0xffff_0000) | get(c, &i.ops[0], 2) as u32;
                if c.fpx != 0 {
                    c.x87_cw_sw = crate::fpx::x87_es(c.x87_cw_sw);
                }
            }
            Op::Fnstcw => set(c, &i.ops[0], 2, (c.x87_cw_sw & 0xffff) as u64),
            Op::Fnstsw => set(c, &i.ops[0], 2, (c.x87_cw_sw >> 16) as u64),
            Op::X87(_) => return crate::x87::exec(c, i),
            Op::Fxsave | Op::Fxrstor => {
                let Operand::Mem(mm) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = ea(c, &mm);
                let nx = if c.bits32 == 1 { 8 } else { 16 };
                let wide = c.bits32 != 1 && i.size == 8;
                if i.op == Op::Fxsave {
                    let mut img = crate::x87::fxsave_image(c, nx);
                    crate::x87::fx_pointers_into(c, &mut img, wide);
                    // up to the last XMM register: the processor does not write the rest
                    // (bytes 464..511 are software's, SDM vol. 1 10.5.1; Rosetta leaves
                    // 416..511 alone too: exec_fuzz)
                    for (k, ch) in img[..160 + 16 * nx].chunks(8).enumerate() {
                        mem::write(
                            a + 8 * k as u64,
                            8,
                            u64::from_le_bytes(ch.try_into().unwrap()),
                        );
                    }
                } else {
                    let mut img = [0u8; 512];
                    for k in 0..64 {
                        img[8 * k..8 * k + 8]
                            .copy_from_slice(&mem::read(a + 8 * k as u64, 8).to_le_bytes());
                    }
                    crate::x87::load_fxsave_image(c, &img, nx);
                    crate::x87::load_fx_pointers(c, &img, wide);
                }
            }
            Op::Rdtsc => {
                let t = guest_rdtsc();
                c.gpr[0] = t as u32 as u64;
                c.gpr[2] = t >> 32;
            }
            // INT1: the trap is raised after the instruction (exec keeps RIP past it)
            Op::Icebp => return Err(Fault::SingleStep),
            Op::Lar | Op::Lsl => {
                let sel = get(c, &src, 2) as u16;
                match gdt_user(sel) {
                    Some(g) => {
                        let v = if i.op == Op::Lar { g.access } else { g.limit };
                        set(c, &d, s, if s == 2 { v as u64 & 0xffff } else { v as u64 });
                        c.flags.set_bits(fl::ZF, fl::ZF);
                    }
                    None => c.flags.set_bits(fl::ZF, 0),
                }
            }
            Op::Sdt(idt) => {
                let Operand::Mem(mm) = d else {
                    return Err(Fault::InvalidOpcode);
                };
                let (limit, base) = if idt { IDTR } else { GDTR };
                // the limit and the base in one image: 6 bytes in 32-bit code, 10 in 64-bit
                let mut img = [0u8; 10];
                img[..2].copy_from_slice(&limit.to_le_bytes());
                img[2..].copy_from_slice(&base.to_le_bytes());
                let n = if c.bits32 == 1 { 6 } else { 10 };
                // all or nothing, as on hardware: the first byte of each page the image touches
                // is probed for writing before any byte is stored, so a destination running
                // into a read-only or unmapped page faults at that page's first byte with
                // memory unchanged (ea_byte also wraps an addr32 operand at 4 GB)
                let page = !(crate::jit::smc::page_size() - 1);
                for k in 0..n {
                    let a = ea_byte(c, &mm, k);
                    if k == 0 || a & page != ea_byte(c, &mm, k - 1) & page {
                        mem::probe_write(a);
                    }
                }
                for (k, b) in img[..n as usize].iter().enumerate() {
                    mem::write(ea_byte(c, &mm, k as u64), 1, *b as u64);
                }
            }
            Op::Smsw => set(c, &d, i.size, CR0 & size_mask(i.size as u64)),
            Op::Ssel(tr) => set(c, &d, i.size, if tr { TR } else { LDTR } as u64),
            Op::Verr(write) => {
                let sel = get(c, &d, 2) as u16;
                let ok = gdt_user(sel).is_some_and(|g| if write { g.writable } else { g.readable });
                c.flags.set_bits(fl::ZF, if ok { fl::ZF } else { 0 });
            }
            // TSC_AUX = the executing CPU's number (Windows sets IA32_TSC_AUX to the processor
            // number; the same as CPUID's x2APIC ID here)
            Op::Rdtscp => {
                let t = guest_rdtsc();
                c.gpr[0] = t as u32 as u64;
                c.gpr[2] = t >> 32;
                c.gpr[1] = crate::cpuid::topo::current_cpu() as u64;
            }
            // CF = 1 with a value; CF = 0 and a zero destination when the OS entropy source
            // failed (rand.rs); OF/SF/ZF/AF/PF = 0 either way
            Op::Rdrand(seed) => {
                let v = if seed {
                    crate::rand::rdseed()
                } else {
                    crate::rand::rdrand()
                };
                set(
                    c,
                    &d,
                    i.size,
                    v.unwrap_or(0) & crate::flags::size_mask(i.size as u64),
                );
                c.flags
                    .set_bits(fl::ARITH, if v.is_some() { fl::CF } else { 0 });
            }
            // ADCX / ADOX: dest + src + CF (OF), carry out to CF (OF) only
            Op::Adx(of) => {
                let (a, b) = (get(c, &d, i.size), get(c, &src, i.size));
                let cin = if of { c.flags.of() } else { c.flags.cf() } as u64;
                let (r, cout) = if i.size == 8 {
                    let (r1, c1) = a.overflowing_add(b);
                    let (r2, c2) = r1.overflowing_add(cin);
                    (r2, c1 || c2)
                } else {
                    let w = (a as u32 as u64) + (b as u32 as u64) + cin;
                    (w as u32 as u64, w >> 32 != 0)
                };
                set(c, &d, i.size, r);
                let bit = if of { fl::OF } else { fl::CF };
                c.flags.set_bits(bit, if cout { bit } else { 0 });
            }
            _ => return exec_sse(c, i),
        }
    }
    Ok(())
}

fn shift(f: &mut FlagState, op: Op, sz: u64, a: u64, cnt: u64, bits: u64) -> u64 {
    let m = size_mask(sz);
    let sb = 1u64 << (bits - 1);
    match op {
        Op::Shl => {
            let r = if cnt >= 64 { 0 } else { (a << cnt) & m };
            f.set(flags::SHL, sz, r, a, cnt);
            r
        }
        Op::Shr => {
            let r = if cnt >= 64 { 0 } else { a >> cnt };
            f.set(flags::SHR, sz, r, a, cnt);
            r
        }
        Op::Sar => {
            let r = ((sext(a, sz) as i64) >> cnt.min(63)) as u64 & m;
            f.set(flags::SAR, sz, r, a, cnt);
            r
        }
        Op::Rol | Op::Ror => {
            let k = cnt % bits;
            let r = if op == Op::Rol {
                if k == 0 {
                    a
                } else {
                    ((a << k) | (a >> (bits - k))) & m
                }
            } else if k == 0 {
                a
            } else {
                ((a >> k) | (a << (bits - k))) & m
            };
            let (cf, of) = if op == Op::Rol {
                let cf = r & 1 != 0;
                (cf, ((r & sb) != 0) ^ cf)
            } else {
                let msb = r & sb != 0;
                let msb2 = r & (sb >> 1) != 0;
                (msb, msb ^ msb2)
            };
            let mut v = f.rflags() & !(fl::CF | fl::OF);
            v |= cf as u64 | (of as u64) << 11;
            f.set_rflags(v);
            r
        }
        _ => {
            // RCL/RCR through CF: rotate a (bits+1)-bit value.
            let k = match sz {
                1 => cnt % 9,
                2 => cnt % 17,
                _ => cnt,
            };
            let mut cf = f.cf() as u64;
            let mut r = a;
            for _ in 0..k {
                if op == Op::Rcl {
                    let out = (r >> (bits - 1)) & 1;
                    r = ((r << 1) | cf) & m;
                    cf = out;
                } else {
                    let out = r & 1;
                    r = (r >> 1) | (cf << (bits - 1));
                    cf = out;
                }
            }
            let of = if op == Op::Rcl {
                ((r & sb) != 0) as u64 ^ cf
            } else {
                (((r & sb) != 0) ^ ((r & (sb >> 1)) != 0)) as u64
            };
            let mut v = f.rflags() & !(fl::CF | fl::OF);
            v |= cf | of << 11;
            f.set_rflags(v);
            r
        }
    }
}

/// DAA/DAS/AAA/AAS/AAM/AAD (Intel SDM vol. 2 pseudo-code).
fn bcd(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    let al = c.gpr[0] & 0xff;
    let ah = (c.gpr[0] >> 8) & 0xff;
    let (cf, af) = (c.flags.cf(), c.flags.af());
    let set_al = |c: &mut CpuState, v: u64| c.gpr[0] = (c.gpr[0] & !0xff) | (v & 0xff);
    let szp = |v: u64| {
        let v = v & 0xff;
        let mut f = 0;
        if v == 0 {
            f |= fl::ZF;
        }
        if v & 0x80 != 0 {
            f |= fl::SF;
        }
        if v.count_ones().is_multiple_of(2) {
            f |= fl::PF;
        }
        f
    };
    let mut f = 0u64;
    match i.op {
        Op::Daa | Op::Das => {
            let mut v = al;
            let mut ncf = false;
            if al & 0xf > 9 || af {
                v = if i.op == Op::Daa {
                    ncf = cf || al > 0xff - 6;
                    al + 6
                } else {
                    ncf = cf || al < 6;
                    al.wrapping_sub(6)
                } & 0xff;
                f |= fl::AF;
            }
            if al > 0x99 || cf {
                v = if i.op == Op::Daa {
                    v + 0x60
                } else {
                    v.wrapping_sub(0x60)
                } & 0xff;
                ncf = true;
            }
            if ncf {
                f |= fl::CF;
            }
            set_al(c, v);
            f |= szp(v);
        }
        Op::Aaa | Op::Aas => {
            let ax = c.gpr[0] & 0xffff;
            let nax = if al & 0xf > 9 || af {
                f |= fl::AF | fl::CF;
                if i.op == Op::Aaa {
                    ax.wrapping_add(0x106)
                } else {
                    ((ax.wrapping_sub(6)) & 0xff) | ((ah.wrapping_sub(1) & 0xff) << 8)
                }
            } else {
                ax
            };
            let nax = (nax & 0xff00) | (nax & 0x0f);
            c.gpr[0] = (c.gpr[0] & !0xffff) | (nax & 0xffff);
            f |= szp(nax);
        }
        Op::Aam => {
            let Operand::Imm(base) = i.ops[0] else {
                return Err(Fault::InvalidOpcode);
            };
            let base = base as u64 & 0xff;
            if base == 0 {
                return Err(Fault::DivideError);
            }
            let (q, r) = (al / base, al % base);
            c.gpr[0] = (c.gpr[0] & !0xffff) | (q << 8) | r;
            f |= szp(r);
        }
        _ => {
            let Operand::Imm(base) = i.ops[0] else {
                return Err(Fault::InvalidOpcode);
            };
            let v = (al + ah * (base as u64 & 0xff)) & 0xff;
            c.gpr[0] &= !0xffff;
            c.gpr[0] |= v;
            f |= szp(v);
        }
    }
    c.flags.set_bits(fl::ARITH, f);
    Ok(())
}

/// The base a string instruction's FS or GS override (`Inst::seg`) adds to its source
/// address, DS:rSI; 0 without one.
fn string_src_base(c: &CpuState, i: &Inst) -> u64 {
    match i.seg {
        Seg::None => 0,
        Seg::Fs => c.fs_base,
        Seg::Gs => c.gs_base,
    }
}

/// The width of a string instruction's pointers and count under the address-size prefix
/// (`Inst::addr_ovr`): 16 in 32-bit code, 32 in 64-bit code; None without the prefix.
fn narrow_width(c: &CpuState, i: &Inst) -> Option<u32> {
    i.addr_ovr.then_some(if c.bits32 == 1 { 16 } else { 32 })
}

/// Order guest memory accesses against updates to `c` so a host fault caught by
/// `jit/fault.rs` observes exact x86 state in `c` even in optimised builds (`c` is a
/// `noalias` reference no other thread reaches, so a compiler fence does not stop LLVM from
/// hoisting `c.gpr`/`c.flags` into registers or reordering updates across faulting accesses;
/// an empty `asm!` taking `c` without `nomem`/`readonly` does).
#[inline(always)]
fn state_barrier(c: &mut CpuState) {
    // SAFETY: an empty template, no register or memory is changed.
    unsafe {
        std::arch::asm!(
            "/* {0} */",
            in(reg) std::ptr::from_mut(c),
            options(nostack, preserves_flags),
        );
    }
}

/// [`string_op`] with the address-size prefix (`Inst::addr_ovr`), `bits` wide (SDM vol. 2,
/// MOVS/STOS/LODS/CMPS/SCAS and REP: the address-size attribute picks the registers). The
/// segments are flat, so the offsets are the addresses, but for a source under an FS or GS
/// override, whose base is added to the truncated SI or ESI ([`string_src_base`]).
/// - 16 (32-bit code): the pointers are SI and DI and the REP count is CX; each wraps at 16
///   bits and its register's upper half is kept.
/// - 32 (64-bit code, audit D3): ESI, EDI and ECX; each wraps at 32 bits, and a register the
///   instruction writes is zero-extended into its 64 bits, as every 32-bit register write.
///   One it does not write keeps its upper half: every register when REP finds ECX = 0, RCX
///   without REP, RSI in STOS and SCAS, RDI in LODS (measured on an AMD EPYC 9004,
///   15 Nov 2026: `rep stosb` with RCX = 0xabcdef00_00000000 changes nothing).
///
/// A REP runs whole in here, also as the JIT's helper, where a suspension request waits for
/// the next block entry. The wait is bounded: the pointers sweep the low 4 GiB (64 KiB at 16
/// bits, where they wrap inside mapped memory only if the guest mapped all of it) and reach
/// the unmapped first pages within 2^32 / size iterations, seconds at worst. [`string_op`]'s
/// own loops have the same property.
unsafe fn string_op_narrow(c: &mut CpuState, i: &Inst, bits: u32) {
    let s = i.size;
    let sz = s as u64;
    let mask = if bits == 16 { 0xffff } else { 0xffff_ffffu64 };
    let keep = if bits == 16 { !0xffffu64 } else { 0 };
    let step = if c.flags.rflags & fl::DF != 0 {
        sz.wrapping_neg()
    } else {
        sz
    };
    let rep = i.rep != Rep::None;
    let low = |c: &CpuState, r: usize| c.gpr[r] & mask;
    let add = |c: &mut CpuState, r: usize, d: u64| {
        c.gpr[r] = (c.gpr[r] & keep) | (c.gpr[r].wrapping_add(d) & mask);
    };
    let base = string_src_base(c, i);
    loop {
        if rep && low(c, reg::RCX) == 0 {
            break;
        }
        let (si, di) = (low(c, reg::RSI).wrapping_add(base), low(c, reg::RDI));
        // SAFETY: SI and DI address guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
        unsafe {
            match i.op {
                Op::Movs => {
                    mem::write(di, s, mem::read(si, s));
                    state_barrier(c);
                    add(c, reg::RSI, step);
                    add(c, reg::RDI, step);
                }
                Op::Stos => {
                    mem::write(di, s, c.gpr[0]);
                    state_barrier(c);
                    add(c, reg::RDI, step);
                }
                Op::Lods => {
                    let v = mem::read(si, s);
                    state_barrier(c);
                    gpr_set(c, 0, s, v);
                    add(c, reg::RSI, step);
                }
                Op::Cmps => {
                    let (a, b) = (mem::read(si, s), mem::read(di, s));
                    state_barrier(c);
                    c.flags.set(flags::SUB, sz, a.wrapping_sub(b), a, b);
                    add(c, reg::RSI, step);
                    add(c, reg::RDI, step);
                }
                _ => {
                    let (a, b) = (gpr_get(c, 0, s), mem::read(di, s));
                    state_barrier(c);
                    c.flags.set(flags::SUB, sz, a.wrapping_sub(b), a, b);
                    add(c, reg::RDI, step);
                }
            }
        }
        if !rep {
            break;
        }
        add(c, reg::RCX, u64::MAX);
        if matches!(i.op, Op::Cmps | Op::Scas) {
            let z = c.flags.zf();
            if (i.rep == Rep::Rep && !z) || (i.rep == Rep::Repne && z) {
                break;
            }
        }
        // commits the updated registers/flags to `c` before the next iteration's access.
        state_barrier(c);
    }
}

#[cfg(test)]
thread_local! {
    /// Runs of [`string_op`]'s bulk REP MOVS copy so far on this thread (for the unit tests; a
    /// shipped build has no counter).
    static MOVS_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Runs of [`string_op`]'s bulk REP STOS fill so far on this thread (for the unit tests).
    static STOS_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

unsafe fn string_op(c: &mut CpuState, i: &Inst) {
    if let Some(bits) = narrow_width(c, i) {
        // SAFETY: this fn's contract is string_op_narrow's
        return unsafe { string_op_narrow(c, i, bits) };
    }
    let s = i.size;
    let sz = s as u64;
    let step = if c.flags.rflags & fl::DF != 0 {
        (sz as i64).wrapping_neg() as u64
    } else {
        sz
    };
    let rep = i.rep != Rep::None;
    let cmp = matches!(i.op, Op::Cmps | Op::Scas);
    // (the source's address is RSI plus this; RSI itself steps as without an override)
    let base = string_src_base(c, i);
    // SAFETY: RSI/RDI and the count address guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        // Fast paths: forward REP MOVS / STOS without overlap hazards.
        if rep && step == sz && !cmp {
            let n = c.gpr[reg::RCX];
            let bytes = n.wrapping_mul(sz);
            let (di, si) = (c.gpr[reg::RDI], c.gpr[reg::RSI]);
            let from = si.wrapping_add(base);
            match i.op {
                // Disjoint ranges (each start at least `bytes` from the other, modulo 2^64; a count
                // that could wrap `bytes` takes the loop below): one element at a time and a
                // memmove give the same memory. Overlapping ones take the loop, x86's by
                // construction (a destination above the source is a fill; a destination below it
                // would match a memmove only if every fault left the registers where the copy had
                // got to). The copy goes in runs inside one page of the source and one of the
                // destination, the registers stepped after each: a fault in a run is on its first
                // access (a run lies in two whole pages), so it reports the faulting iteration's
                // RCX, RSI and RDI and memory holds the elements before it, as on a CPU. An
                // element across a page boundary is moved alone.
                Op::Movs
                    if n != 0
                        && n >> 40 == 0
                        && from.wrapping_sub(di) >= bytes
                        && di.wrapping_sub(from) >= bytes =>
                {
                    let ps = crate::jit::smc::page_size();
                    let sh = sz.trailing_zeros();
                    let (mut src, mut dst, mut left) = (si, di, n);
                    while left != 0 {
                        let from = src.wrapping_add(base);
                        let room = if mem::is_kusd_page(from) || mem::is_kusd_page(dst) {
                            0
                        } else {
                            (ps - (from & (ps - 1)).max(dst & (ps - 1))) >> sh
                        };
                        let k = room.min(left).max(1);
                        if room == 0 {
                            mem::write(dst, s, mem::read(from, s));
                        } else {
                            #[cfg(test)]
                            MOVS_RUNS.with(|r| r.set(r.get() + 1));
                            std::ptr::copy(from as *const u8, dst as *mut u8, (k << sh) as usize);
                        }
                        state_barrier(c);
                        src = src.wrapping_add(k << sh);
                        dst = dst.wrapping_add(k << sh);
                        left -= k;
                        c.gpr[reg::RSI] = src;
                        c.gpr[reg::RDI] = dst;
                        c.gpr[reg::RCX] = left;
                        state_barrier(c);
                    }
                    return;
                }
                // Page-bounded runs (mirroring Op::Movs above): every byte of a run lies in one
                // host page, so a fault in a run is on its first access before anything in that
                // page is stored, reporting the faulting element's RDI and RCX with all earlier
                // elements written. An element across a page boundary is stored alone.
                Op::Stos if n != 0 => {
                    let ps = crate::jit::smc::page_size();
                    let sh = sz.trailing_zeros();
                    let val = c.gpr[0];
                    let b = val as u8;
                    let same_byte =
                        s == 1 || ((val ^ u64::from_ne_bytes([b; 8])) & flags::size_mask(sz) == 0);
                    let (mut dst, mut left) = (di, n);
                    while left != 0 {
                        let room = if mem::is_kusd_page(dst) {
                            0
                        } else {
                            (ps - (dst & (ps - 1))) >> sh
                        };
                        let k = room.min(left).max(1);
                        if room == 0 {
                            mem::write(dst, s, val);
                        } else if same_byte {
                            #[cfg(test)]
                            STOS_RUNS.with(|r| r.set(r.get() + 1));
                            std::ptr::write_bytes(dst as *mut u8, b, (k << sh) as usize);
                        } else {
                            #[cfg(test)]
                            STOS_RUNS.with(|r| r.set(r.get() + 1));
                            match s {
                                2 => {
                                    let v = val as u16;
                                    for j in 0..k {
                                        (dst.wrapping_add(j << 1) as *mut u16).write_unaligned(v);
                                    }
                                }
                                4 => {
                                    let v = val as u32;
                                    for j in 0..k {
                                        (dst.wrapping_add(j << 2) as *mut u32).write_unaligned(v);
                                    }
                                }
                                _ => {
                                    for j in 0..k {
                                        (dst.wrapping_add(j << 3) as *mut u64).write_unaligned(val);
                                    }
                                }
                            }
                        }
                        state_barrier(c);
                        dst = dst.wrapping_add(k << sh);
                        left -= k;
                        c.gpr[reg::RDI] = dst;
                        c.gpr[reg::RCX] = left;
                        state_barrier(c);
                    }
                    return;
                }
                _ => {}
            }
        }
        loop {
            if rep && c.gpr[reg::RCX] == 0 {
                break;
            }
            let (di, si) = (c.gpr[reg::RDI], c.gpr[reg::RSI]);
            let from = si.wrapping_add(base);
            match i.op {
                Op::Movs => {
                    mem::write(di, s, mem::read(from, s));
                    state_barrier(c);
                    c.gpr[reg::RSI] = si.wrapping_add(step);
                    c.gpr[reg::RDI] = di.wrapping_add(step);
                }
                Op::Stos => {
                    mem::write(di, s, c.gpr[0]);
                    state_barrier(c);
                    c.gpr[reg::RDI] = di.wrapping_add(step);
                }
                Op::Lods => {
                    let v = mem::read(from, s);
                    state_barrier(c);
                    gpr_set(c, 0, s, v);
                    c.gpr[reg::RSI] = si.wrapping_add(step);
                }
                Op::Cmps => {
                    let (a, b) = (mem::read(from, s), mem::read(di, s));
                    state_barrier(c);
                    c.flags.set(flags::SUB, sz, a.wrapping_sub(b), a, b);
                    c.gpr[reg::RSI] = si.wrapping_add(step);
                    c.gpr[reg::RDI] = di.wrapping_add(step);
                }
                _ => {
                    let (a, b) = (gpr_get(c, 0, s), mem::read(di, s));
                    state_barrier(c);
                    c.flags.set(flags::SUB, sz, a.wrapping_sub(b), a, b);
                    c.gpr[reg::RDI] = di.wrapping_add(step);
                }
            }
            if !rep {
                break;
            }
            c.gpr[reg::RCX] -= 1;
            if cmp {
                let z = c.flags.zf();
                if (i.rep == Rep::Rep && !z) || (i.rep == Rep::Repne && z) {
                    break;
                }
            }
            state_barrier(c);
        }
    }
}

#[cfg(test)]
use crate::cpuid::{CPUID1_EDX_CLFSH, topo};

/// CPUID from the process's profile table ([`crate::cpuid`]: one table feeds CPUID, the PF_*
/// mask and the XSTATE report).
fn cpuid(c: &mut CpuState) {
    crate::cpuid::cpuid(c);
}

/// RDTSC's value: the host's virtual counter CNTVCT_EL0 (24 MHz on Apple silicon, the rate of
/// `mach_absolute_time`, which reads the same counter minus the time asleep). The JIT reads it
/// with the same MRS, so translated and interpreted RDTSC share one monotonic clock.
///
/// Ordered: the counter is read after every earlier instruction completed, as RDTSC after
/// LFENCE and RDTSCP are on x86 (the interpreter runs RDTSCP and the RDTSCs the JIT leaves to
/// it). CNTVCTSS_EL0, the self-synchronised view, where FEAT_ECV exists (M2 and later), else
/// ISB then CNTVCT_EL0 (M1), as Linux's arch_timer_read_cntvct_el0 does. A DSB ISH before it
/// waits for the earlier loads to complete (a DMB only orders them against later memory
/// accesses, and the counter read is not one): a value another thread published with its own
/// ordered read is never above this one (faithful.c tsc.cross_thread). The DSB costs tens of
/// nanoseconds, nothing next to an interpreted instruction. The JIT's LFENCE; RDTSC keeps the
/// fence's DMB plus ISB / CNTVCTSS (translate.rs `Op::Rdtsc`) for now: the cross-thread test
/// passes in both modes with it, and a DSB there would be paid by every LFENCE; RDTSC of a
/// timing loop; switching it waits for a measurement (STATE-x86-faults.md).
pub fn rdtsc() -> u64 {
    let v: u64;
    if crate::jit::has_ecv() {
        // SAFETY: as below; CNTVCTSS_EL0 (S3_3_C14_C0_6) exists with FEAT_ECV (checked).
        unsafe {
            std::arch::asm!("dsb ish", "mrs {v}, S3_3_C14_C0_6", v = out(reg) v, options(nostack))
        };
    } else {
        // SAFETY: reading the virtual counter (EL0 access is enabled on macOS); barriers only.
        unsafe {
            std::arch::asm!("dsb ish", "isb", "mrs {v}, cntvct_el0", v = out(reg) v, options(nostack))
        };
    }
    v
}

/// The guest's RDTSC and RDTSCP: [`rdtsc`] shifted left by [`crate::cpuid::tsc_shift`] (0
/// unless TSC-PAUSE's scaling is on; the JIT shifts by the same amount).
pub fn guest_rdtsc() -> u64 {
    rdtsc() << crate::cpuid::tsc_shift()
}

/// SSE3 / SSSE3 (Intel SDM vol. 2 operation sections).
unsafe fn exec_vx(c: &mut CpuState, i: &Inst, v: decode::Vx) -> Result<(), Fault> {
    let Operand::Xmm(dn) = i.ops[0] else {
        return Err(Fault::InvalidOpcode);
    };
    let a = c.xmm[dn as usize];
    // an m128 source must be 16-byte aligned (#GP: SDM exception class 4), except LDDQU's;
    // MOVDDUP reads an m64 (emu-perf review: these were not checked, while the JIT checked
    // PSHUFB's and PALIGNR's; both check the same now)
    // SAFETY: a memory source operand: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    let b = unsafe {
        if v == decode::Vx::Lddqu {
            xget_raw(c, &i.ops[1])?
        } else {
            xget(c, &i.ops[1])?
        }
    };
    let n = match i.ops[2] {
        Operand::Imm(n) => n as u8,
        _ if matches!(
            v,
            decode::Vx::Palignr | decode::Vx::Pclmulqdq | decode::Vx::Aeskeygenassist
        ) =>
        {
            return Err(Fault::InvalidOpcode);
        }
        _ => 0,
    };
    c.xmm[dn as usize] = vx_compute(v, a, b, n);
    Ok(())
}

/// The SSE3/SSSE3 operation `v` on 128-bit `a` (destination) and `b` (source); `n` is
/// PALIGNR's byte shift.
fn vx_compute(v: decode::Vx, a: [u64; 2], b: [u64; 2], n: u8) -> [u64; 2] {
    use decode::Vx;
    let ab = xmm_bytes(a);
    let bb = xmm_bytes(b);
    let f32s = |v: [u64; 2]| {
        [
            f32::from_bits(v[0] as u32),
            f32::from_bits((v[0] >> 32) as u32),
            f32::from_bits(v[1] as u32),
            f32::from_bits((v[1] >> 32) as u32),
        ]
    };
    let pack32 = |x: [u32; 4]| {
        [
            x[0] as u64 | (x[1] as u64) << 32,
            x[2] as u64 | (x[3] as u64) << 32,
        ]
    };
    let ps = |x: [f32; 4]| {
        pack32([
            x[0].to_bits(),
            x[1].to_bits(),
            x[2].to_bits(),
            x[3].to_bits(),
        ])
    };
    let words = |x: [u8; 16]| {
        let mut w = [0i16; 8];
        for k in 0..8 {
            w[k] = i16::from_le_bytes([x[2 * k], x[2 * k + 1]]);
        }
        w
    };
    let dwords = |x: [u8; 16]| {
        let mut w = [0i32; 4];
        for k in 0..4 {
            w[k] = i32::from_le_bytes([x[4 * k], x[4 * k + 1], x[4 * k + 2], x[4 * k + 3]]);
        }
        w
    };
    let from_words = |w: [i16; 8]| {
        let mut o = [0u8; 16];
        for k in 0..8 {
            o[2 * k..2 * k + 2].copy_from_slice(&w[k].to_le_bytes());
        }
        xmm_from(o)
    };
    let from_dwords = |w: [i32; 4]| pack32([w[0] as u32, w[1] as u32, w[2] as u32, w[3] as u32]);
    let r: [u64; 2] = match v {
        Vx::Movddup => [b[0], b[0]],
        Vx::Movsldup => {
            let x = f32s(b);
            ps([x[0], x[0], x[2], x[2]])
        }
        Vx::Movshdup => {
            let x = f32s(b);
            ps([x[1], x[1], x[3], x[3]])
        }
        Vx::Lddqu => b,
        Vx::AddsubPs | Vx::HaddPs | Vx::HsubPs => {
            let (x, y) = (f32s(a), f32s(b));
            let o = match v {
                Vx::AddsubPs => [
                    hop32(x[0], y[0], false),
                    hop32(x[1], y[1], true),
                    hop32(x[2], y[2], false),
                    hop32(x[3], y[3], true),
                ],
                Vx::HaddPs => [
                    hop32(x[0], x[1], true),
                    hop32(x[2], x[3], true),
                    hop32(y[0], y[1], true),
                    hop32(y[2], y[3], true),
                ],
                _ => [
                    hop32(x[0], x[1], false),
                    hop32(x[2], x[3], false),
                    hop32(y[0], y[1], false),
                    hop32(y[2], y[3], false),
                ],
            };
            ps(o)
        }
        Vx::AddsubPd | Vx::HaddPd | Vx::HsubPd => {
            let (x0, x1) = (f64::from_bits(a[0]), f64::from_bits(a[1]));
            let (y0, y1) = (f64::from_bits(b[0]), f64::from_bits(b[1]));
            let o = match v {
                Vx::AddsubPd => [hop64(x0, y0, false), hop64(x1, y1, true)],
                Vx::HaddPd => [hop64(x0, x1, true), hop64(y0, y1, true)],
                _ => [hop64(x0, x1, false), hop64(y0, y1, false)],
            };
            [o[0].to_bits(), o[1].to_bits()]
        }
        Vx::Pshufb => {
            let mut o = [0u8; 16];
            for k in 0..16 {
                o[k] = if bb[k] & 0x80 != 0 {
                    0
                } else {
                    ab[(bb[k] & 15) as usize]
                };
            }
            xmm_from(o)
        }
        Vx::Phaddw | Vx::Phsubw | Vx::Phaddsw | Vx::Phsubsw => {
            let (x, y) = (words(ab), words(bb));
            let f = |p: i16, q: i16| -> i16 {
                match v {
                    Vx::Phaddw => p.wrapping_add(q),
                    Vx::Phsubw => p.wrapping_sub(q),
                    Vx::Phaddsw => p.saturating_add(q),
                    _ => p.saturating_sub(q),
                }
            };
            let mut o = [0i16; 8];
            for k in 0..4 {
                o[k] = f(x[2 * k], x[2 * k + 1]);
                o[4 + k] = f(y[2 * k], y[2 * k + 1]);
            }
            from_words(o)
        }
        Vx::Phaddd | Vx::Phsubd => {
            let (x, y) = (dwords(ab), dwords(bb));
            let f = |p: i32, q: i32| {
                if v == Vx::Phaddd {
                    p.wrapping_add(q)
                } else {
                    p.wrapping_sub(q)
                }
            };
            from_dwords([f(x[0], x[1]), f(x[2], x[3]), f(y[0], y[1]), f(y[2], y[3])])
        }
        Vx::Pmaddubsw => {
            let mut o = [0i16; 8];
            for k in 0..8 {
                let p = ab[2 * k] as i32 * (bb[2 * k] as i8) as i32
                    + ab[2 * k + 1] as i32 * (bb[2 * k + 1] as i8) as i32;
                o[k] = p.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
            from_words(o)
        }
        Vx::Pmulhrsw => {
            let (x, y) = (words(ab), words(bb));
            let mut o = [0i16; 8];
            for k in 0..8 {
                o[k] = ((((x[k] as i32 * y[k] as i32) >> 14) + 1) >> 1) as i16;
            }
            from_words(o)
        }
        Vx::Psignb => {
            let mut o = [0u8; 16];
            for k in 0..16 {
                let s = bb[k] as i8;
                o[k] = match s.signum() {
                    -1 => (ab[k] as i8).wrapping_neg() as u8,
                    0 => 0,
                    _ => ab[k],
                };
            }
            xmm_from(o)
        }
        Vx::Psignw => {
            let (x, y) = (words(ab), words(bb));
            let mut o = [0i16; 8];
            for k in 0..8 {
                o[k] = match y[k].signum() {
                    -1 => x[k].wrapping_neg(),
                    0 => 0,
                    _ => x[k],
                };
            }
            from_words(o)
        }
        Vx::Psignd => {
            let (x, y) = (dwords(ab), dwords(bb));
            let mut o = [0i32; 4];
            for k in 0..4 {
                o[k] = match y[k].signum() {
                    -1 => x[k].wrapping_neg(),
                    0 => 0,
                    _ => x[k],
                };
            }
            from_dwords(o)
        }
        Vx::Pabsb => {
            let mut o = [0u8; 16];
            for k in 0..16 {
                o[k] = (bb[k] as i8).unsigned_abs();
            }
            xmm_from(o)
        }
        Vx::Pabsw => {
            let y = words(bb);
            let mut o = [0i16; 8];
            for k in 0..8 {
                o[k] = y[k].unsigned_abs() as i16;
            }
            from_words(o)
        }
        Vx::Pabsd => {
            let y = dwords(bb);
            from_dwords([
                y[0].unsigned_abs() as i32,
                y[1].unsigned_abs() as i32,
                y[2].unsigned_abs() as i32,
                y[3].unsigned_abs() as i32,
            ])
        }
        Vx::Pclmulqdq => clmul(a[(n & 1) as usize], b[((n >> 4) & 1) as usize]),
        Vx::Aesenc => aes::aes(aes::AesOp::Enc, a, b, 0),
        Vx::Aesenclast => aes::aes(aes::AesOp::EncLast, a, b, 0),
        Vx::Aesdec => aes::aes(aes::AesOp::Dec, a, b, 0),
        Vx::Aesdeclast => aes::aes(aes::AesOp::DecLast, a, b, 0),
        Vx::Aesimc => aes::aes(aes::AesOp::Imc, a, b, 0),
        Vx::Aeskeygenassist => aes::aes(aes::AesOp::KeygenAssist, a, b, n),
        Vx::Palignr => {
            // (dest:src) >> 8*n bytes, 32-byte concatenation
            let mut cat = [0u8; 32];
            cat[..16].copy_from_slice(&bb);
            cat[16..].copy_from_slice(&ab);
            let n = n as usize;
            let mut o = [0u8; 16];
            for k in 0..16 {
                o[k] = if n + k < 32 { cat[n + k] } else { 0 };
            }
            xmm_from(o)
        }
    };
    r
}

/// The carry-less (GF(2)[x]) product of two qwords: 127 bits, low qword first.
pub(crate) fn clmul(a: u64, b: u64) -> [u64; 2] {
    let (mut lo, mut hi) = (0u64, 0u64);
    let mut m = b;
    while m != 0 {
        let k = m.trailing_zeros();
        lo ^= a << k;
        if k != 0 {
            hi ^= a >> (64 - k);
        }
        m &= m - 1;
    }
    [lo, hi]
}

/// One single-precision add (or subtract when `add` is false) with SSE NaN semantics.
/// Tests only: reproduce Rosetta's SSE3 horizontal-op NaN quirk (in a subtraction, a NaN taken from the
/// second operand has its sign flipped; x86 keeps it), so random streams that move
/// such a NaN's sign elsewhere (MOVMSKPS, stores, bit ops) can still be compared with Rosetta
/// exactly. Never set outside the oracle tests.
pub static ROSETTA_HOP_NAN_QUIRK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One pair of HADDPS/HSUBPS/ADDSUBPS (`x op y`).
fn hop32(x: f32, y: f32, add: bool) -> f32 {
    let r = fp_bin32(x, y, add);
    if !add
        && !x.is_nan()
        && y.is_nan()
        && ROSETTA_HOP_NAN_QUIRK.load(std::sync::atomic::Ordering::Relaxed)
    {
        return -r;
    }
    r
}

/// One pair of HADDPD/HSUBPD/ADDSUBPD.
fn hop64(x: f64, y: f64, add: bool) -> f64 {
    let r = fp_bin64(x, y, add);
    if !add
        && !x.is_nan()
        && y.is_nan()
        && ROSETTA_HOP_NAN_QUIRK.load(std::sync::atomic::Ordering::Relaxed)
    {
        return -r;
    }
    r
}

fn fp_bin32(x: f32, y: f32, add: bool) -> f32 {
    let op = if add { FpOp::Add } else { FpOp::Sub };
    f32::from_bits(f32_op(op, x.to_bits(), y.to_bits()))
}

fn fp_bin64(x: f64, y: f64, add: bool) -> f64 {
    let op = if add { FpOp::Add } else { FpOp::Sub };
    f64::from_bits(f64_op(op, x.to_bits(), y.to_bits()))
}

unsafe fn exec_sse(c: &mut CpuState, i: &Inst) -> Result<(), Fault> {
    if mmx::is_mmx(i) {
        // an MMX instruction is a waiting one (EMMS too; CVTPI2PS/PD from memory touch no x87
        // state and do not wait, measured in hw-mf-amd-epyc.txt)
        if c.fpx != 0
            && (i.op == Op::Emms || mmx::enters_mmx_state(i))
            && crate::fpx::x87_pending(c.x87_cw_sw)
        {
            return Err(Fault::X87Fp);
        }
        // SAFETY: the same contract as this fn (see `step`)
        return unsafe { mmx::exec(c, i) };
    }
    if sse4::handles(i.op) {
        // SAFETY: the same contract as this fn (see `step`)
        return unsafe { sse4::exec(c, i) };
    }
    let [d, src, third] = i.ops;
    let imm = if let Operand::Imm(v) = third {
        v as u8
    } else {
        0
    };
    let xd = |c: &CpuState| {
        if let Operand::Xmm(n) = d {
            c.xmm[n as usize]
        } else {
            [0, 0]
        }
    };
    let wr = |c: &mut CpuState, v: [u64; 2]| {
        if let Operand::Xmm(n) = d {
            c.xmm[n as usize] = v;
        }
    };
    if let Op::Vx(v) = i.op {
        // SAFETY: the same contract as this fn (see `step`)
        return unsafe { exec_vx(c, i, v) };
    }
    // SAFETY: operand reads and writes go to guest memory: guest addresses are mapped host memory (identity mapping, this fn's contract from `step`); a fault on one is the guest's, taken by jit/fault.rs
    unsafe {
        match i.op {
            Op::MovX { aligned } => {
                if let Operand::Mem(mm) = d {
                    let a = ea(c, &mm);
                    if aligned && !a.is_multiple_of(16) {
                        return Err(Fault::GeneralProtection);
                    }
                    mem::write128(a, xget_raw(c, &src)?);
                } else {
                    let v = if aligned {
                        xget(c, &src)?
                    } else {
                        xget_raw(c, &src)?
                    };
                    wr(c, v);
                }
            }
            Op::Movss | Op::Movsd => {
                let w = if i.op == Op::Movss { 4 } else { 8 };
                match (d, src) {
                    (Operand::Mem(mm), _) => mem::write(ea(c, &mm), w, lane(xget(c, &src)?, w, 0)),
                    (_, Operand::Mem(_)) => {
                        let v = xget(c, &src)?;
                        wr(c, v);
                    }
                    _ => {
                        let mut r = xd(c);
                        set_lane(&mut r, w, 0, lane(xget(c, &src)?, w, 0));
                        wr(c, r);
                    }
                }
            }
            Op::MovdQ => {
                if let Operand::Xmm(_) = d {
                    let v = get(c, &src, i.size);
                    wr(c, [v, 0]);
                } else {
                    let v = xget(c, &src)?[0] & size_mask(i.size as u64);
                    set(c, &d, i.size, v);
                }
            }
            Op::MovqX => {
                if let Operand::Mem(mm) = d {
                    mem::write(ea(c, &mm), 8, xget(c, &src)?[0]);
                } else {
                    let v = xget(c, &src)?;
                    wr(c, [v[0], 0]);
                }
            }
            Op::MovLo | Op::MovHi => {
                let hi = (i.op == Op::MovHi) as usize;
                if let Operand::Mem(mm) = d {
                    mem::write(ea(c, &mm), 8, xget(c, &src)?[hi]);
                } else {
                    let mut r = xd(c);
                    r[hi] = xget(c, &src)?[0];
                    wr(c, r);
                }
            }
            Op::Movhlps => {
                let mut r = xd(c);
                r[0] = xget(c, &src)?[1];
                wr(c, r);
            }
            Op::Movlhps => {
                let mut r = xd(c);
                r[1] = xget(c, &src)?[0];
                wr(c, r);
            }
            Op::Fp(op, ty) => {
                let a = xd(c);
                let b = xget(c, &src)?;
                let r = match ty {
                    FpTy::Ps => map_lanes(a, b, 4, |x, y| f32_op(op, x as u32, y as u32) as u64),
                    FpTy::Pd => map_lanes(a, b, 8, |x, y| f64_op(op, x, y)),
                    FpTy::Ss => {
                        let mut r = a;
                        set_lane(
                            &mut r,
                            4,
                            0,
                            f32_op(op, lane(a, 4, 0) as u32, lane(b, 4, 0) as u32) as u64,
                        );
                        r
                    }
                    FpTy::Sd => [f64_op(op, a[0], b[0]), a[1]],
                };
                wr(c, r);
            }
            Op::Pi(p) => {
                let a = xd(c);
                let b = xget(c, &src)?;
                wr(c, packed_int(p, a, b));
            }
            Op::Pshufd => {
                let b = xget(c, &src)?;
                let mut r = [0u64; 2];
                for k in 0..4 {
                    set_lane(&mut r, 4, k, lane(b, 4, (imm >> (2 * k)) as usize & 3));
                }
                wr(c, r);
            }
            Op::Pshufhw | Op::Pshuflw => {
                let b = xget(c, &src)?;
                let mut r = b;
                let base = if i.op == Op::Pshufhw { 4 } else { 0 };
                for k in 0..4 {
                    set_lane(
                        &mut r,
                        2,
                        base + k,
                        lane(b, 2, base + ((imm >> (2 * k)) as usize & 3)),
                    );
                }
                wr(c, r);
            }
            Op::PshiftImm(kind, w) => {
                let Operand::Imm(n) = src else {
                    return Err(Fault::InvalidOpcode);
                };
                let a = xd(c);
                let n = n as u64;
                let r = match kind {
                    0 => shift_lanes(a, w, n, 0),
                    1 => shift_lanes(a, w, n, 1),
                    2 => shift_lanes(a, w, n, 2),
                    3 | 4 => {
                        let b = xmm_bytes(a);
                        let mut o = [0u8; 16];
                        let n = n.min(16) as usize;
                        for k in 0..16 {
                            o[k] = if kind == 3 {
                                if k + n < 16 { b[k + n] } else { 0 }
                            } else if k >= n {
                                b[k - n]
                            } else {
                                0
                            };
                        }
                        xmm_from(o)
                    }
                    _ => return Err(Fault::InvalidOpcode),
                };
                wr(c, r);
            }
            Op::Pinsrw => {
                let v = get(c, &src, 2) & 0xffff;
                let lane = (imm & 7) as u32;
                let mut r = xd(c);
                let (q, sh) = ((lane / 4) as usize, (lane % 4) * 16);
                r[q] = (r[q] & !(0xffff << sh)) | v << sh;
                wr(c, r);
            }
            Op::Pextrw => {
                let b = xget(c, &src)?;
                let lane = (imm & 7) as u32;
                set(
                    c,
                    &d,
                    4,
                    (b[(lane / 4) as usize] >> ((lane % 4) * 16)) & 0xffff,
                );
            }
            Op::Maskmovdqu => {
                let (Operand::Xmm(dn), Operand::Mem(m)) = (d, third) else {
                    return Err(Fault::InvalidOpcode);
                };
                let data = xmm_bytes(c.xmm[dn as usize]);
                let mask = xmm_bytes(xget(c, &src)?);
                masked_store(c, &m, &data, &mask);
            }
            Op::Pmovmskb => {
                let b = xmm_bytes(xget(c, &src)?);
                let mut r = 0u64;
                for (k, x) in b.iter().enumerate() {
                    r |= ((x >> 7) as u64) << k;
                }
                set(c, &d, 4, r);
            }
            Op::Movmsk(dbl) => {
                let b = xget(c, &src)?;
                let r = if dbl {
                    (b[0] >> 63) | (b[1] >> 63) << 1
                } else {
                    (0..4).map(|k| (lane(b, 4, k) >> 31) << k).sum()
                };
                set(c, &d, 4, r);
            }
            Op::Shufps => {
                let a = xd(c);
                let b = xget(c, &src)?;
                let mut r = [0u64; 2];
                set_lane(&mut r, 4, 0, lane(a, 4, imm as usize & 3));
                set_lane(&mut r, 4, 1, lane(a, 4, (imm >> 2) as usize & 3));
                set_lane(&mut r, 4, 2, lane(b, 4, (imm >> 4) as usize & 3));
                set_lane(&mut r, 4, 3, lane(b, 4, (imm >> 6) as usize & 3));
                wr(c, r);
            }
            Op::Shufpd => {
                let a = xd(c);
                let b = xget(c, &src)?;
                wr(c, [a[imm as usize & 1], b[(imm >> 1) as usize & 1]]);
            }
            Op::Unpcklps | Op::Unpckhps | Op::Unpcklpd | Op::Unpckhpd => {
                let a = xd(c);
                let b = xget(c, &src)?;
                let p = match i.op {
                    Op::Unpcklps => Pi::UnpackLo(4),
                    Op::Unpckhps => Pi::UnpackHi(4),
                    Op::Unpcklpd => Pi::UnpackLo(8),
                    _ => Pi::UnpackHi(8),
                };
                wr(c, packed_int(p, a, b));
            }
            Op::Cvtsi2f(dbl) => {
                let v = sext(get(c, &src, i.size), i.size as u64) as i64;
                let mut r = xd(c);
                if dbl {
                    r[0] = i_to_d(v);
                } else {
                    set_lane(&mut r, 4, 0, i_to_s(v) as u64);
                }
                wr(c, r);
            }
            Op::Cvtf2si(dbl, trunc) => {
                let b = xget(c, &src)?;
                let f = if dbl {
                    cvt_in64(b[0])
                } else {
                    cvt_in32(b[0] as u32)
                };
                let v = f_to_int(f, i.size, cvt_mode(c, trunc));
                set(c, &d, i.size, v);
            }
            Op::Cvtss2sd => {
                let b = xget(c, &src)?;
                sse_in32(b[0] as u32, b[0] as u32, false);
                let mut r = xd(c);
                r[0] = f32_to_f64(b[0] as u32);
                wr(c, r);
            }
            Op::Cvtsd2ss => {
                let b = xget(c, &src)?;
                sse_in64(b[0], b[0], false);
                let mut r = xd(c);
                set_lane(&mut r, 4, 0, f64_to_f32(b[0]) as u64);
                wr(c, r);
            }
            Op::Cvtdq2ps => {
                let b = xget(c, &src)?;
                let r = map_lanes(b, b, 4, |x, _| i_to_s(x as u32 as i32 as i64) as u64);
                wr(c, r);
            }
            Op::Cvtps2dq(trunc) => {
                let b = xget(c, &src)?;
                let mode = cvt_mode(c, trunc);
                let r = map_lanes(b, b, 4, |x, _| f_to_int(cvt_in32(x as u32), 4, mode));
                wr(c, r);
            }
            Op::Cvtdq2pd => {
                let b = xget(c, &src)?;
                let lo = (lane(b, 4, 0) as u32 as i32) as f64;
                let hi = (lane(b, 4, 1) as u32 as i32) as f64;
                wr(c, [lo.to_bits(), hi.to_bits()]);
            }
            Op::Cvtpd2dq(trunc) => {
                let b = xget(c, &src)?;
                let mode = cvt_mode(c, trunc);
                let lo = f_to_int(cvt_in64(b[0]), 4, mode);
                let hi = f_to_int(cvt_in64(b[1]), 4, mode);
                wr(c, [lo | hi << 32, 0]);
            }
            Op::Cvtps2pd => {
                let b = xget(c, &src)?;
                sse_in32(lane(b, 4, 0) as u32, lane(b, 4, 0) as u32, false);
                sse_in32(lane(b, 4, 1) as u32, lane(b, 4, 1) as u32, false);
                wr(
                    c,
                    [
                        f32_to_f64(lane(b, 4, 0) as u32),
                        f32_to_f64(lane(b, 4, 1) as u32),
                    ],
                );
            }
            Op::Cvtpd2ps => {
                let b = xget(c, &src)?;
                sse_in64(b[0], b[0], false);
                sse_in64(b[1], b[1], false);
                wr(
                    c,
                    [f64_to_f32(b[0]) as u64 | (f64_to_f32(b[1]) as u64) << 32, 0],
                );
            }
            Op::Comi(dbl, signal) => {
                let a = xd(c);
                let b = xget(c, &src)?;
                if dbl {
                    sse_in64(a[0], b[0], signal);
                } else {
                    sse_in32(a[0] as u32, b[0] as u32, signal);
                }
                let (x, y) = if dbl {
                    (cvt_in64(a[0]), cvt_in64(b[0]))
                } else {
                    (cvt_in32(a[0] as u32), cvt_in32(b[0] as u32))
                };
                let f = if x.is_nan() || y.is_nan() {
                    fl::ZF | fl::PF | fl::CF
                } else if x < y {
                    fl::CF
                } else if x == y {
                    fl::ZF
                } else {
                    0
                };
                c.flags.set_bits(fl::ARITH, f);
            }
            Op::Cmpf(ty) => {
                let a = xd(c);
                let b = xget(c, &src)?;
                // LT, LE, NLT, NLE signal on QNaNs too
                let signal = matches!(imm & 7, 1 | 2 | 5 | 6);
                let p4 = |x: u64, y: u64| {
                    sse_in32(x as u32, y as u32, signal);
                    let (x, y) = (cvt_in32(x as u32), cvt_in32(y as u32));
                    if fcmp_pred(imm, x < y, x == y, x.is_nan() || y.is_nan()) {
                        0xffff_ffff
                    } else {
                        0
                    }
                };
                let p8 = |x: u64, y: u64| {
                    sse_in64(x, y, signal);
                    let (x, y) = (cvt_in64(x), cvt_in64(y));
                    if fcmp_pred(imm, x < y, x == y, x.is_nan() || y.is_nan()) {
                        u64::MAX
                    } else {
                        0
                    }
                };
                let r = match ty {
                    FpTy::Ps => map_lanes(a, b, 4, p4),
                    FpTy::Pd => map_lanes(a, b, 8, p8),
                    FpTy::Ss => {
                        let mut r = a;
                        set_lane(&mut r, 4, 0, p4(lane(a, 4, 0), lane(b, 4, 0)));
                        r
                    }
                    FpTy::Sd => [p8(a[0], b[0]), a[1]],
                };
                wr(c, r);
            }
            Op::Ldmxcsr => {
                c.mxcsr = get(c, &d, 4) as u32;
            }
            Op::Stmxcsr => {
                let v = c.mxcsr as u64;
                set(c, &d, 4, v);
            }
            _ => return Err(Fault::InvalidOpcode),
        }
    }
    Ok(())
}

/// Lane shift: kind 0 = logical right, 1 = arithmetic right, 2 = left.
fn shift_lanes(a: [u64; 2], w: u8, n: u64, kind: u8) -> [u64; 2] {
    let bits = w as u64 * 8;
    map_lanes(a, a, w, |x, _| match kind {
        0 => {
            if n >= bits {
                0
            } else {
                x >> n
            }
        }
        1 => ((sext(x, w as u64) as i64) >> n.min(bits - 1)) as u64 & size_mask(w as u64),
        _ => {
            if n >= bits {
                0
            } else {
                (x << n) & size_mask(w as u64)
            }
        }
    })
}

fn packed_int(p: Pi, a: [u64; 2], b: [u64; 2]) -> [u64; 2] {
    let sx = |x: u64, w: u8| sext(x, w as u64) as i64;
    match p {
        Pi::Add(w) => map_lanes(a, b, w, |x, y| x.wrapping_add(y)),
        Pi::Sub(w) => map_lanes(a, b, w, |x, y| x.wrapping_sub(y)),
        Pi::AddSat(w, true) => map_lanes(a, b, w, |x, y| sat_s(sx(x, w) + sx(y, w), w)),
        Pi::AddSat(w, false) => map_lanes(a, b, w, |x, y| sat_u(x as i64 + y as i64, w)),
        Pi::SubSat(w, true) => map_lanes(a, b, w, |x, y| sat_s(sx(x, w) - sx(y, w), w)),
        Pi::SubSat(w, false) => map_lanes(a, b, w, |x, y| sat_u(x as i64 - y as i64, w)),
        Pi::CmpEq(w) => map_lanes(a, b, w, |x, y| if x == y { u64::MAX } else { 0 }),
        Pi::CmpGt(w) => map_lanes(
            a,
            b,
            w,
            |x, y| if sx(x, w) > sx(y, w) { u64::MAX } else { 0 },
        ),
        Pi::MulLo16 => map_lanes(a, b, 2, |x, y| (sx(x, 2) * sx(y, 2)) as u64),
        Pi::MulHi16(true) => map_lanes(a, b, 2, |x, y| ((sx(x, 2) * sx(y, 2)) >> 16) as u64),
        Pi::MulHi16(false) => map_lanes(a, b, 2, |x, y| (x * y) >> 16),
        Pi::MulUdq => [
            (a[0] as u32 as u64) * (b[0] as u32 as u64),
            (a[1] as u32 as u64) * (b[1] as u32 as u64),
        ],
        Pi::Maddwd => {
            let mut r = [0u64; 2];
            for k in 0..4 {
                let v = (sx(lane(a, 2, 2 * k), 2) * sx(lane(b, 2, 2 * k), 2))
                    .wrapping_add(sx(lane(a, 2, 2 * k + 1), 2) * sx(lane(b, 2, 2 * k + 1), 2));
                set_lane(&mut r, 4, k, v as u64);
            }
            r
        }
        Pi::MinU8 => map_lanes(a, b, 1, |x, y| x.min(y)),
        Pi::MaxU8 => map_lanes(a, b, 1, |x, y| x.max(y)),
        Pi::MinS16 => map_lanes(a, b, 2, |x, y| if sx(x, 2) < sx(y, 2) { x } else { y }),
        Pi::MaxS16 => map_lanes(a, b, 2, |x, y| if sx(x, 2) > sx(y, 2) { x } else { y }),
        Pi::Avg(w) => map_lanes(a, b, w, |x, y| (x + y + 1) >> 1),
        Pi::Sadbw => {
            let (ab, bb) = (xmm_bytes(a), xmm_bytes(b));
            let sum = |r: std::ops::Range<usize>| {
                r.map(|k| (ab[k] as i64 - bb[k] as i64).unsigned_abs())
                    .sum::<u64>()
            };
            [sum(0..8), sum(8..16)]
        }
        Pi::UnpackLo(w) | Pi::UnpackHi(w) => {
            let n = 8 / w as usize;
            let base = if matches!(p, Pi::UnpackHi(_)) { n } else { 0 };
            let mut r = [0u64; 2];
            for k in 0..n {
                set_lane(&mut r, w, 2 * k, lane(a, w, base + k));
                set_lane(&mut r, w, 2 * k + 1, lane(b, w, base + k));
            }
            r
        }
        Pi::PackSs(w) => {
            let n = 16 / w as usize;
            let h = w / 2;
            let mut r = [0u64; 2];
            for k in 0..n {
                set_lane(&mut r, h, k, sat_s(sx(lane(a, w, k), w), h));
                set_lane(&mut r, h, k + n, sat_s(sx(lane(b, w, k), w), h));
            }
            r
        }
        Pi::PackUs16 => {
            let mut r = [0u64; 2];
            for k in 0..8 {
                set_lane(&mut r, 1, k, sat_u(sx(lane(a, 2, k), 2), 1));
                set_lane(&mut r, 1, k + 8, sat_u(sx(lane(b, 2, k), 2), 1));
            }
            r
        }
        Pi::And => [a[0] & b[0], a[1] & b[1]],
        Pi::AndN => [!a[0] & b[0], !a[1] & b[1]],
        Pi::Or => [a[0] | b[0], a[1] | b[1]],
        Pi::Xor => [a[0] ^ b[0], a[1] ^ b[1]],
        Pi::ShlV(w) => shift_lanes(a, w, b[0], 2),
        Pi::ShrV(w) => shift_lanes(a, w, b[0], 0),
        Pi::SarV(w) => shift_lanes(a, w, b[0], 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn run(code: &[u8], c: &mut CpuState) -> Result<(), Fault> {
        let mut buf = code.to_vec();
        buf.extend_from_slice(&[0x90; 16]);
        c.rip = buf.as_ptr() as u64;
        let end = c.rip + code.len() as u64;
        while c.rip != end {
            // SAFETY: the caller's contract: `buf` holds the code (16 NOPs of slack for the decoder) and the
            // test's memory operands point into its own buffers
            unsafe { step(c)? };
        }
        Ok(())
    }

    /// Hardware semantics where Rosetta 2 deviates (see tests/conformance.rs).
    #[test]
    fn cmpxchg_follows_hardware() {
        let mut c = CpuState::new();
        // cmpxchg ecx, edx with eax=5, edx=3: flags from 5 - 3 (no borrow), eax <- 3
        c.gpr[0] = 0xffff_ffff_0000_0005;
        c.gpr[2] = 3;
        // SAFETY: register operands only; the code is in `run`'s buffer
        unsafe { run(&[0x0f, 0xb1, 0xca], &mut c).unwrap() };
        assert!(!c.flags.cf() && !c.flags.zf() && !c.flags.sf());
        assert_eq!(c.gpr[0], 3);
        // success: RAX keeps its upper half, the destination gets the source
        c.gpr[0] = 0xffff_ffff_0000_0007;
        c.gpr[2] = 7;
        c.gpr[1] = 9;
        // SAFETY: register operands only; the code is in `run`'s buffer
        unsafe { run(&[0x0f, 0xb1, 0xca], &mut c).unwrap() };
        assert!(c.flags.zf());
        assert_eq!((c.gpr[0], c.gpr[2]), (0xffff_ffff_0000_0007, 9));
    }

    /// A forward REP MOVS over disjoint ranges is copied by one memmove
    /// per run inside one page of the source and one of the destination (the registers stepped
    /// after each, so a fault reports the faulting iteration's); one over overlapping ranges is
    /// x86's, an element at a time, and takes no run. (tests/abi_audit.rs has the faults.)
    #[test]
    fn rep_movs_copies_disjoint_ranges_in_page_runs() {
        let ps = crate::jit::smc::page_size() as usize;
        let buf = vec![0u8; 12 * ps];
        let base = (buf.as_ptr() as usize + ps - 1) & !(ps - 1);
        // SAFETY: inside `buf` (twelve pages, the region from its first page boundary is 11).
        let region = || unsafe { std::slice::from_raw_parts_mut(base as *mut u8, 10 * ps) };
        // (the runs, RSI, RDI and RCX after the instruction, and the memory it left)
        let go = |code: &[u8], src: usize, dst: usize, count: u64| {
            for (k, b) in region().iter_mut().enumerate() {
                *b = (k * 7 + 3) as u8;
            }
            let before = region().to_vec();
            let mut c = CpuState::new();
            (c.gpr[reg::RSI], c.gpr[reg::RDI], c.gpr[reg::RCX]) =
                ((base + src) as u64, (base + dst) as u64, count);
            let runs = MOVS_RUNS.with(|r| r.get());
            // SAFETY: the operands point into `buf`, the code is in `run`'s buffer.
            unsafe { run(code, &mut c).unwrap() };
            let runs = MOVS_RUNS.with(|r| r.get()) - runs;
            let regs = [c.gpr[reg::RSI], c.gpr[reg::RDI], c.gpr[reg::RCX]];
            (runs, regs, before, region().to_vec())
        };
        // x86: one element at a time, each read and then written
        let x86 = |mut m: Vec<u8>, src: usize, dst: usize, count: usize, size: usize| {
            for k in 0..count {
                let (s, d) = (src + k * size, dst + k * size);
                m.copy_within(s..s + size, d);
            }
            m
        };
        let movsb = [0xf3, 0xa4];
        let movsd = [0xf3, 0xa5];
        // within one page of each pointer: one run
        let (runs, regs, before, after) = go(&movsb, 8, 4 * ps + 8, 64);
        assert_eq!(runs, 1);
        assert_eq!(regs, [(base + 72) as u64, (base + 4 * ps + 72) as u64, 0]);
        assert_eq!(after, x86(before, 8, 4 * ps + 8, 64, 1));
        // across two page boundaries, both pointers at the same offset: three runs
        let n = 2 * ps + 100;
        let (runs, regs, before, after) = go(&movsb, 8, 4 * ps + 8, n as u64);
        assert_eq!(runs, 3);
        assert_eq!(
            regs,
            [(base + 8 + n) as u64, (base + 4 * ps + 8 + n) as u64, 0]
        );
        assert_eq!(after, x86(before, 8, 4 * ps + 8, n, 1));
        // the pointers a half page apart: a run ends at every boundary of either (5)
        let (runs, _, before, after) = go(&movsb, 8, 4 * ps + ps / 2, 2 * ps as u64);
        assert_eq!(runs, 5);
        assert_eq!(after, x86(before, 8, 4 * ps + ps / 2, 2 * ps, 1));
        // elements across page boundaries (the first one's source starts 2 bytes before one)
        let (_, regs, before, after) = go(&movsd, ps - 2, 4 * ps + 64, 0x400);
        assert_eq!(regs[2], 0);
        assert_eq!(after, x86(before, ps - 2, 4 * ps + 64, 0x400, 4));
        // overlapping ranges: no run, the memory x86 gives; the same address too
        for (src, dst) in [
            (100, 101),
            (100, 99),
            (100, 100),
            (100, 100 + 0x3ff),
            (100 + 0x3ff, 100),
        ] {
            let (runs, regs, before, after) = go(&movsb, src, dst, 0x400);
            assert_eq!(runs, 0, "src {src} dst {dst}");
            assert_eq!(
                regs,
                [(base + src + 0x400) as u64, (base + dst + 0x400) as u64, 0]
            );
            assert_eq!(
                after,
                x86(before, src, dst, 0x400, 1),
                "src {src} dst {dst}"
            );
        }
        // disjoint again right where the ranges stop overlapping: a run
        let (runs, _, _, _) = go(&movsb, 100, 100 + 0x400, 0x400);
        assert_eq!(runs, 1);
        drop(buf);
    }

    /// Forward REP STOS fills in page-bounded runs (all element sizes; elements across
    /// a page boundary are stored alone; zero count and backward DF=1 take no run).
    #[test]
    fn rep_stos_fills_in_page_runs() {
        let ps = crate::jit::smc::page_size() as usize;
        let buf = vec![0u8; 6 * ps];
        let base = (buf.as_ptr() as usize + ps - 1) & !(ps - 1);
        // SAFETY: inside `buf` (six pages, the region from its first page boundary is 5).
        let region = || unsafe { std::slice::from_raw_parts_mut(base as *mut u8, 4 * ps) };
        let go = |code: &[u8], dst: usize, count: u64, rax: u64, df: bool| {
            region().fill(0xee);
            let mut c = CpuState::new();
            c.gpr[reg::RDI] = (base + dst) as u64;
            c.gpr[reg::RCX] = count;
            c.gpr[0] = rax;
            if df {
                c.flags.rflags |= fl::DF;
            }
            let runs = STOS_RUNS.with(|r| r.get());
            // SAFETY: destination lies inside `buf`, code in `run`'s buffer.
            unsafe { run(code, &mut c).unwrap() };
            let runs = STOS_RUNS.with(|r| r.get()) - runs;
            (runs, [c.gpr[reg::RDI], c.gpr[reg::RCX]], region().to_vec())
        };
        let x86 = |dst: usize, count: usize, size: usize, rax: u64, df: bool| {
            let mut m = vec![0xeeu8; 4 * ps];
            for k in 0..count {
                let at = if df { dst - k * size } else { dst + k * size };
                for b in 0..size {
                    m[at + b] = (rax >> (8 * b)) as u8;
                }
            }
            m
        };
        let stosb = [0xf3, 0xaa];
        let stosw = [0x66, 0xf3, 0xab];
        let stosd = [0xf3, 0xab];
        let stosq = [0xf3, 0x48, 0xab];
        // within one page: one run
        let (runs, regs, after) = go(&stosb, 8, 64, 0x5a, false);
        assert_eq!(runs, 1);
        assert_eq!(regs, [(base + 72) as u64, 0]);
        assert_eq!(after, x86(8, 64, 1, 0x5a, false));
        // across two page boundaries: three runs
        let n = 2 * ps + 100;
        let (runs, regs, after) = go(&stosb, 8, n as u64, 0x33, false);
        assert_eq!(runs, 3);
        assert_eq!(regs, [(base + 8 + n) as u64, 0]);
        assert_eq!(after, x86(8, n, 1, 0x33, false));
        // multi-byte sizes (same-byte and distinct-byte values) straddling page boundaries
        for (code, size) in [(&stosw[..], 2), (&stosd[..], 4), (&stosq[..], 8)] {
            for rax in [0u64, 0x5a5a_5a5a_5a5a_5a5a, 0x0102_0304_0506_0708] {
                let dst = ps - 13;
                let count = (2 * ps) / size;
                let (runs, regs, after) = go(code, dst, count as u64, rax, false);
                assert!(runs >= 3, "size {size} rax {rax:#x} runs {runs}");
                assert_eq!(regs, [(base + dst + count * size) as u64, 0]);
                assert_eq!(after, x86(dst, count, size, rax, false));
            }
        }
        // zero count and backward (DF=1): no fast-path run
        let (runs, regs, after) = go(&stosb, 8, 0, 0x5a, false);
        assert_eq!(runs, 0);
        assert_eq!(regs, [(base + 8) as u64, 0]);
        assert_eq!(after, vec![0xee; 4 * ps]);
        let (runs, regs, after) = go(&stosq, 2 * ps + 8, 32, 0x0102_0304_0506_0708, true);
        assert_eq!(runs, 0);
        assert_eq!(regs, [(base + 2 * ps + 8 - 32 * 8) as u64, 0]);
        assert_eq!(after, x86(2 * ps + 8, 32, 8, 0x0102_0304_0506_0708, true));
        drop(buf);
    }

    /// CPUID topology: one package of single-thread cores, coherent across leaves 1, 4
    /// and 0xB (Wicked Engine divides by leaf 0xB's SMT count; review of da0b6292: the CPU
    /// count and the executing CPU's ID agree everywhere).
    #[test]
    fn cpuid_topology_is_coherent() {
        let mut c = CpuState::new();
        let mut leaf = |l: u64, sub: u64| {
            c.gpr[0] = l;
            c.gpr[1] = sub;
            cpuid(&mut c);
            [c.gpr[0], c.gpr[3], c.gpr[1], c.gpr[2]].map(|r| r as u32)
        };
        let n = topo::logical();
        let span = topo::id_span();
        assert!(span >= n && span < 2 * n.max(1) + 1, "{span} {n}");
        let l1 = leaf(1, 0);
        assert_eq!(l1[1] >> 8 & 0xff, 8, "CLFLUSH line");
        assert_eq!(l1[1] >> 16 & 0xff, span, "addressable IDs");
        assert!(l1[1] >> 24 < n, "APIC ID below the CPU count");
        assert_eq!(l1[3] >> 28 & 1, u32::from(n > 1), "HTT");
        assert_eq!(leaf(2, 0)[0], 0x00ff_ff01);
        for (sub, ty) in [(0, 0x121), (1, 0x122), (2, 0xc143)] {
            let l4 = leaf(4, sub);
            assert_eq!(l4[0] & 0x3ff_ffff, ty, "leaf 4.{sub}");
            assert_eq!((l4[0] >> 26) + 1, span, "leaf 4.{sub} cores");
        }
        assert_eq!(leaf(4, 3), [0; 4]);
        if avx::reported() {
            let smt = leaf(0xb, 0);
            assert_eq!((smt[1], smt[2] >> 8 & 0xff, smt[0]), (1, 1, 0), "SMT level");
            let core = leaf(0xb, 1);
            assert_eq!((core[1], core[2] >> 8 & 0xff), (n, 2), "core level");
            assert_eq!(1 << core[0], span, "core-level shift");
            assert!(core[3] < n, "x2APIC ID");
            assert_eq!(leaf(0xb, 2)[2] >> 8 & 0xff, 0, "then an invalid level");
        }
        // above the max leaves: the highest basic leaf's data (Intel), never zeros
        let max = leaf(0, 0)[0];
        assert!(max == 7 || max == 0xd, "{max:#x}");
        for l in [max + 1, 0x4000_0000, 0x8000_0009, 0xffff_ffff] {
            assert_eq!(leaf(l.into(), 0), leaf(max.into(), 0), "leaf {l:#x}");
        }
        assert!(n <= 64 && span <= 64, "leaf 4's 6-bit core field");
    }

    /// Java HotSpot's start-up guarantee (vm_version_x86.cpp): CPUID.1 reports CLFLUSH and its
    /// line size, and CLFLUSH itself executes.
    #[test]
    fn cpuid_reports_clflush_and_it_executes() {
        let mut c = CpuState::new();
        c.gpr[0] = 1;
        c.gpr[1] = 0;
        // SAFETY: register operands only; the code is in `run`'s buffer
        unsafe { run(&[0x0f, 0xa2], &mut c).unwrap() };
        assert_ne!(c.gpr[2] as u32 & CPUID1_EDX_CLFSH, 0, "CPUID.1:EDX.CLFSH");
        assert_eq!(
            (c.gpr[3] >> 8) & 0xff,
            8,
            "CPUID.1:EBX[15:8] = 64-byte lines"
        );
        let line = [0u8; 64];
        c.gpr[reg::RSI] = line.as_ptr() as u64;
        // clflush [rsi]
        // SAFETY: RSI points at `line`
        assert_eq!(unsafe { run(&[0x0f, 0xae, 0x3e], &mut c) }, Ok(()));
    }

    /// MASKMOVDQU / MASKMOVQ with 32-bit addressing: the bytes past offset 0xffff_ffff wrap to
    /// offset 0 before the segment base is added (review of app-v4: they went above 4 GB).
    #[test]
    fn maskmov_addr32_wraps_at_4gb() {
        let mut buf = vec![0xeeu8; 32];
        let mut c = CpuState::new();
        c.fs_base = buf.as_mut_ptr() as u64;
        // fs: addr32 maskmovdqu %xmm1,%xmm0 at edi = -8: bytes 8..15 selected, at fs:0..7
        c.gpr[reg::RDI] = 0xffff_fff8;
        c.xmm[0] = [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908];
        c.xmm[1] = [0, u64::MAX];
        // SAFETY: the selected bytes land in `buf` (the fs base) once the offset wraps
        let r = unsafe { run(&[0x64, 0x67, 0x66, 0x0f, 0xf7, 0xc1], &mut c) };
        assert_eq!(r, Ok(()));
        assert_eq!(&buf[..9], &[8, 9, 10, 11, 12, 13, 14, 15, 0xee]);
        // fs: addr32 maskmovq %mm1,%mm0 at edi = -4: bytes 4..7 selected, at fs:0..3
        c.gpr[reg::RDI] = 0xffff_fffc;
        crate::x87::mmx_set(&mut c, 0, 0x2726_2524_2322_2120);
        crate::x87::mmx_set(&mut c, 1, 0x8080_8080_0000_0000);
        // SAFETY: as above
        let r = unsafe { run(&[0x64, 0x67, 0x0f, 0xf7, 0xc1], &mut c) };
        assert_eq!(r, Ok(()));
        assert_eq!(&buf[..5], &[0x24, 0x25, 0x26, 0x27, 12]);
        drop(buf);
    }

    #[test]
    fn maskmov_probe_points_cover_both_runs_of_a_wrap() {
        let pts = |v: &[u64]| probe_points(v.iter().copied()).collect::<Vec<_>>();
        // one run (gaps of unselected bytes inside it): its two ends
        assert_eq!(pts(&[0x1000, 0x1003, 0x100f]), vec![0x1000, 0x100f]);
        assert_eq!(pts(&[0x1000]), vec![0x1000]);
        // an addr32 wrap with a segment base B = 0x5ff8: bytes at B + 0xffff_fffc.. then at B..
        let b = 0x5ff8u64;
        let before = [b + 0xffff_fffc, b + 0xffff_fffd, b + 0xffff_ffff];
        let after = [b, b + 1, b + 0xb];
        let all: Vec<u64> = before.iter().chain(after.iter()).copied().collect();
        assert_eq!(pts(&all), vec![before[0], before[2], after[0], after[2]]);
        // a wrap with one selected byte after it
        assert_eq!(pts(&[b + 0xffff_ffff, b]), vec![b + 0xffff_ffff, b]);
    }

    #[test]
    fn movdqa_misaligned_faults() {
        let buf = [0u8; 48];
        let mut c = CpuState::new();
        let a = (buf.as_ptr() as u64 + 15) & !15;
        c.gpr[reg::RSI] = a + 1;
        // movdqa xmm0, [rsi]
        assert_eq!(
            // SAFETY: RSI points into `buf` (16 bytes readable at a + 1 within its 48)
            unsafe { run(&[0x66, 0x0f, 0x6f, 0x06], &mut c) },
            Err(Fault::GeneralProtection)
        );
        c.gpr[reg::RSI] = a;
        // SAFETY: RSI = a, 16 readable bytes inside `buf`
        assert_eq!(unsafe { run(&[0x66, 0x0f, 0x6f, 0x06], &mut c) }, Ok(()));
    }
}
