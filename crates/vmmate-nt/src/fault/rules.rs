// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The fault rules of the native arm64 host (docs/designs/k6-threads-signals.md §3): pure
//! decisions, no side effects except the W^X live-lock counter the caller owns. ntdll.so's
//! signal handlers and `virtual_handle_fault` gather the inputs, call these, and carry out the
//! verdict (mprotect, stack growth, the exception record). Written from the ARMv8 ESR layout,
//! the Windows-on-ARM BRK conventions and NT's exception codes; Wine's C (signal_arm64.c,
//! virtual.c) is the oracle (`VMMATE_NT_FAULT=verify` compares both on every fault).

/// `EXCEPTION_RECORD.ExceptionInformation[0]` of an access violation.
pub const ACC_READ: u32 = 0;
pub const ACC_WRITE: u32 = 1;
pub const ACC_EXECUTE: u32 = 8;

/// Decodes the access kind of a data/instruction abort from the host's ESR_EL1 (macOS:
/// `__es.__esr`). EC 0x20-0x23 (instruction abort, PC alignment) is an execute fault; otherwise
/// WnR (bit 6) tells a write from a read. Cache-maintenance aborts (CM, bit 8) set WnR and are
/// reported as writes, as Wine does (k6 design §3.1 "candidate rules").
pub const fn access(esr: u64) -> u32 {
    if esr & 0xf000_0000 == 0x8000_0000 {
        ACC_EXECUTE
    } else if esr & 0x40 != 0 {
        ACC_WRITE
    } else {
        ACC_READ
    }
}

/// Wine's `VPROT_*` page bits (dlls/ntdll/unix/virtual.c).
pub mod vprot {
    pub const READ: u32 = 0x01;
    pub const WRITE: u32 = 0x02;
    pub const EXEC: u32 = 0x04;
    pub const WRITECOPY: u32 = 0x08;
    pub const GUARD: u32 = 0x10;
    pub const COMMITTED: u32 = 0x20;
    pub const WRITEWATCH: u32 = 0x40;
}

/// Inputs of [`memory`] beside the page's protection (`VMM_FI_*` in vmmate_nt.h).
pub mod input {
    /// The host refuses writable+executable pages (macOS arm64 without MAP_JIT): W^X flips apply.
    pub const HOST_WX: u32 = 1;
    /// The page belongs to a guest (x86) view: never natively executable, not even by a flip.
    pub const GUEST: u32 = 2;
    /// The handler runs on the signal stack (a fault while handling a fault): no guard pages.
    pub const SIGSTACK: u32 = 4;
    /// Writes to executable memory raise `STATUS_IN_PAGE_ERROR` (process option on, the thread
    /// has a TEB and is not inside an allowed-writes scope).
    pub const WRITE_EXC: u32 = 8;
    /// The Rust VM keeps per-4 KiB guard and write-watch state on 16 KiB host pages.
    pub const VM_4K: u32 = 16;
}

/// Verdicts of [`memory`] (`VMM_FAULT_*` in vmmate_nt.h): what `virtual_handle_fault` does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Mem {
    /// No rule resolves it: STATUS_ACCESS_VIOLATION.
    Violation = 0,
    /// W^X: an execute fault on a Windows-RWX page kept RW: make the host page RX.
    WxToRx = 1,
    /// W^X: a write fault on a Windows-RWX page now RX: make the host page RW.
    WxToRw = 2,
    /// A guard page: grow the thread stack or clear the guard (per 4 KiB with [`input::VM_4K`]).
    Guard = 3,
    /// A write-watched executable page with write exceptions on: STATUS_IN_PAGE_ERROR with
    /// STATUS_EXECUTABLE_MEMORY_WRITE.
    ExecWrite = 4,
    /// A write-watched page, per 4 KiB (the Rust VM records it and unprotects the host page).
    WatchVm4k = 5,
    /// A write-watched page: drop the watch bit and unprotect the host page.
    Watch = 6,
    /// A write fault on a page with no rule: resolved if the page is writable now (another
    /// thread's flip or watch reset raced with this fault).
    WriteRecheck = 7,
}

impl Mem {
    pub const fn from_u32(v: u32) -> Option<Mem> {
        Some(match v {
            0 => Mem::Violation,
            1 => Mem::WxToRx,
            2 => Mem::WxToRw,
            3 => Mem::Guard,
            4 => Mem::ExecWrite,
            5 => Mem::WatchVm4k,
            6 => Mem::Watch,
            7 => Mem::WriteRecheck,
            _ => return None,
        })
    }
}

/// Set in [`memory`]'s result when the W^X live-lock rule fired at this fault (the message is
/// already written).
pub const LIVELOCK: u32 = 0x100;

/// Flips at the same pc and host page before the W^X rule gives up: an instruction that writes
/// its own 16 KiB host page (a 4 KiB-aligned image with code and data in one host page) can
/// never run with the page RW or RX alone.
pub const LIVELOCK_FLIPS: u64 = 64;

/// Per-thread state of the live-lock rule: last page, last pc, repeats.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Livelock {
    pub page: u64,
    pub pc: u64,
    pub count: u64,
}

impl Livelock {
    /// Counts a W^X candidate at (`page`, `pc`); true when this one is the 64th in a row (the
    /// counter restarts, so a still-looping instruction is reported again 64 faults later).
    pub fn hit(&mut self, page: u64, pc: u64) -> bool {
        if page != self.page || pc != self.pc {
            *self = Livelock { page, pc, count: 0 };
            return false;
        }
        self.count += 1;
        if self.count < LIVELOCK_FLIPS {
            return false;
        }
        self.count = 0;
        true
    }
}

/// The memory-fault rule table of `virtual_handle_fault` (in order: W^X flip, guard page,
/// write watch, recheck). `vp` is the faulting host page's `VPROT_*`, `err` the access kind,
/// `inp` the [`input`] bits; the live-lock counter is consulted only when every other W^X
/// condition holds. Returns a [`Mem`] verdict, plus [`LIVELOCK`] when the W^X rule gave up.
pub fn memory(vp: u32, err: u32, inp: u32, page: u64, pc: u64, ll: &mut Livelock) -> u32 {
    use vprot::*;
    let writable = vp & (WRITE | WRITECOPY) != 0;
    let mut extra = 0;
    if inp & input::HOST_WX != 0
        && vp & COMMITTED != 0
        && vp & EXEC != 0
        && vp & GUARD == 0
        && inp & input::GUEST == 0
    {
        if ll.hit(page, pc) {
            extra = LIVELOCK;
        } else {
            if err == ACC_EXECUTE && writable {
                return Mem::WxToRx as u32;
            }
            if err == ACC_WRITE && writable && vp & WRITEWATCH == 0 {
                return Mem::WxToRw as u32;
            }
        }
    }
    let v = if inp & input::SIGSTACK == 0 && vp & GUARD != 0 {
        Mem::Guard
    } else if err == ACC_WRITE {
        if vp & WRITEWATCH != 0 {
            if inp & input::WRITE_EXC != 0 && vp & EXEC != 0 && writable {
                Mem::ExecWrite
            } else if inp & input::VM_4K != 0 {
                Mem::WatchVm4k
            } else {
                Mem::Watch
            }
        } else {
            Mem::WriteRecheck
        }
    } else {
        Mem::Violation
    };
    v as u32 | extra
}

/// NT status codes the trap and illegal-instruction rules produce.
pub mod status {
    pub const BREAKPOINT: u32 = 0x8000_0003;
    pub const SINGLE_STEP: u32 = 0x8000_0004;
    pub const ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
    pub const INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
    pub const STACK_BUFFER_OVERRUN: u32 = 0xC000_0409;
    pub const ASSERTION_FAILURE: u32 = 0xC000_0420;
}

/// `siginfo.si_code` of SIGTRAP (the same on Darwin and Linux).
pub const TRAP_BRKPT: i32 = 1;
pub const TRAP_TRACE: i32 = 2;

/// PSTATE.nRW (bit 4): the thread runs AArch32 (WoW) code.
const PSTATE_AARCH32: u64 = 0x10;

/// Whether `pc` holds an A64 instruction that can be read (AArch64 state, 4-byte aligned).
const fn a64(pc: u64, pstate: u64) -> bool {
    pstate & PSTATE_AARCH32 == 0 && pc & 3 == 0
}

/// Flags of [`trap`]'s verdict.
pub mod trapf {
    /// The exception's context resumes after the BRK (`__debugbreak`: pc + 4).
    pub const SKIP: u32 = 1;
    /// EXCEPTION_NONCONTINUABLE.
    pub const NONCONTINUABLE: u32 = 2;
    /// ExceptionInformation[0] = x0 (`__fastfail`'s code).
    pub const INFO0_X0: u32 = 4;
    /// Raised at once with NtRaiseException (`__fastfail`), before the usual dispatch.
    pub const RAISE_NOW: u32 = 8;
}

/// A SIGTRAP's exception: (code, number of parameters, [`trapf`] flags), packed by [`pack_trap`].
/// `insn` is the A64 word at pc (read by the caller only when [`a64`] holds; 0 otherwise).
///
/// - macOS delivers a BRK with `si_code` 0 instead of TRAP_BRKPT (engine patches-arm64 0016).
/// - BRK immediates follow Windows on ARM: 0xf000 `__debugbreak` (continuable after the BRK),
///   0xf001 assertion, 0xf003 `__fastfail` (non-continuable, code in x0), 0xf004 integer
///   division by zero; any other BRK is an illegal instruction.
/// - A BRK seen in AArch32 state, or at a misaligned pc, keeps code 0 (Wine's behaviour).
pub const fn trap(si_code: i32, pc: u64, pstate: u64, insn: u32) -> (u32, u32, u32) {
    let readable = a64(pc, pstate);
    let mut code = si_code;
    if cfg!(target_vendor = "apple") && code == 0 && readable && insn & 0xffe0_001f == 0xd420_0000 {
        code = TRAP_BRKPT;
    }
    match code {
        TRAP_TRACE => (status::SINGLE_STEP, 0, 0),
        TRAP_BRKPT => {
            if !readable {
                return (0, 0, 0);
            }
            match (insn >> 5) & 0xffff {
                0xf000 => (status::BREAKPOINT, 1, trapf::SKIP),
                0xf001 => (status::ASSERTION_FAILURE, 0, 0),
                0xf003 => (
                    status::STACK_BUFFER_OVERRUN,
                    1,
                    trapf::NONCONTINUABLE | trapf::INFO0_X0 | trapf::RAISE_NOW,
                ),
                0xf004 => (status::INT_DIVIDE_BY_ZERO, 0, 0),
                _ => (status::ILLEGAL_INSTRUCTION, 0, 0),
            }
        }
        _ => (status::ILLEGAL_INSTRUCTION, 0, 0),
    }
}

/// `code | nparams << 32 | flags << 40`.
pub const fn pack_trap(t: (u32, u32, u32)) -> u64 {
    t.0 as u64 | (t.1 as u64) << 32 | (t.2 as u64) << 40
}

/// Whether a trap needs the instruction word (so the caller reads it only then): a BRK
/// (TRAP_BRKPT, or `si_code` 0 on macOS) in AArch64 state at an aligned pc. Never for a
/// single step (TRAP_TRACE) or any other code: pc may be unmapped there (a step over `br x0`
/// with a bad x0) and a read would fault inside the SIGTRAP handler (Wine reads only for a BRK).
pub const fn trap_needs_insn(si_code: i32, pc: u64, pstate: u64) -> bool {
    let brk = si_code == TRAP_BRKPT || (cfg!(target_vendor = "apple") && si_code == 0);
    brk && a64(pc, pstate)
}

/// Whether a SIGILL needs the instruction word: AArch64 state at an aligned pc (the faulting
/// instruction itself, which the CPU just fetched).
pub const fn ill_needs_insn(pc: u64, pstate: u64) -> bool {
    a64(pc, pstate)
}

/// A SIGILL in AArch64 code: `mrs xN, CurrentEL` (EL0 cannot read it; Windows code probing the
/// exception level expects 0) is emulated. Returns 1 + N to write 0 to xN and step over it
/// (N = 31 is xzr: step only), 0 to raise EXCEPTION_ILLEGAL_INSTRUCTION.
pub const fn illegal(pc: u64, pstate: u64, insn: u32) -> u32 {
    if a64(pc, pstate) && insn & !0x1f == 0xd538_4240 {
        1 + (insn & 0x1f)
    } else {
        0
    }
}

/// NT codes of SIGFPE (arm64 hardware never traps on FP or integer division: these come from
/// `raise`/`pthread_kill` or a debugger).
pub mod fpe_status {
    pub const ARRAY_BOUNDS_EXCEEDED: u32 = 0xC000_008C;
    pub const FLT_DIVIDE_BY_ZERO: u32 = 0xC000_008E;
    pub const FLT_INEXACT_RESULT: u32 = 0xC000_008F;
    pub const FLT_INVALID_OPERATION: u32 = 0xC000_0090;
    pub const FLT_OVERFLOW: u32 = 0xC000_0091;
    pub const FLT_UNDERFLOW: u32 = 0xC000_0093;
    pub const INT_OVERFLOW: u32 = 0xC000_0095;
}

/// `FPE_*` si_codes of the host: (FLTDIV, FLTOVF, FLTUND, FLTRES, FLTINV, FLTSUB, INTDIV, INTOVF).
#[cfg(target_vendor = "apple")]
const FPE_CODES: [i32; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
#[cfg(not(target_vendor = "apple"))]
const FPE_CODES: [i32; 8] = [3, 4, 5, 6, 7, 8, 1, 2];

/// A SIGFPE's exception code from its `si_code` (low 16 bits, as Wine): FPE_FLTINV and any
/// unknown code are an invalid operation.
pub const fn fpe(si_code: i32) -> u32 {
    use fpe_status::*;
    let c = si_code & 0xffff;
    let f = FPE_CODES;
    if c == f[0] {
        FLT_DIVIDE_BY_ZERO
    } else if c == f[1] {
        FLT_OVERFLOW
    } else if c == f[2] {
        FLT_UNDERFLOW
    } else if c == f[3] {
        FLT_INEXACT_RESULT
    } else if c == f[5] {
        ARRAY_BOUNDS_EXCEEDED
    } else if c == f[6] {
        status::INT_DIVIDE_BY_ZERO
    } else if c == f[7] {
        INT_OVERFLOW
    } else {
        FLT_INVALID_OPERATION
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vprot::*;

    #[test]
    fn esr_access_kinds() {
        // EC 0x20 instruction abort from EL0, 0x21 same EL, 0x22 pc alignment
        assert_eq!(access(0x8200_000f), ACC_EXECUTE);
        assert_eq!(access(0x8600_000f), ACC_EXECUTE);
        assert_eq!(access(0x8a00_0000), ACC_EXECUTE);
        // EC 0x24 data abort: WnR set / clear
        assert_eq!(access(0x9200_004f), ACC_WRITE);
        assert_eq!(access(0x9200_000f), ACC_READ);
        // cache maintenance sets WnR: a write, as in Wine
        assert_eq!(access(0x9200_014f), ACC_WRITE);
        assert_eq!(access(0), ACC_READ);
    }

    const RWX: u32 = COMMITTED | READ | WRITE | EXEC;

    fn mem(vp: u32, err: u32, inp: u32) -> u32 {
        memory(vp, err, inp, 0x1000_0000, 0x2000, &mut Livelock::default())
    }

    #[test]
    fn wx_flips() {
        let h = input::HOST_WX;
        assert_eq!(mem(RWX, ACC_EXECUTE, h), Mem::WxToRx as u32);
        assert_eq!(mem(RWX, ACC_WRITE, h), Mem::WxToRw as u32);
        assert_eq!(
            mem(COMMITTED | EXEC | WRITECOPY, ACC_WRITE, h),
            Mem::WxToRw as u32
        );
        // a write-watched RWX page: the watch decides, not the flip
        assert_eq!(mem(RWX | WRITEWATCH, ACC_WRITE, h), Mem::Watch as u32);
        assert_eq!(mem(RWX | WRITEWATCH, ACC_EXECUTE, h), Mem::WxToRx as u32);
        // no flip without the host rule, on guest views, guard pages, RX-only pages, reads
        assert_eq!(mem(RWX, ACC_EXECUTE, 0), Mem::Violation as u32);
        assert_eq!(
            mem(RWX, ACC_EXECUTE, h | input::GUEST),
            Mem::Violation as u32
        );
        assert_eq!(mem(RWX | GUARD, ACC_EXECUTE, h), Mem::Guard as u32);
        assert_eq!(
            mem(COMMITTED | READ | EXEC, ACC_WRITE, h),
            Mem::WriteRecheck as u32
        );
        assert_eq!(mem(RWX, ACC_READ, h), Mem::Violation as u32);
        // uncommitted
        assert_eq!(
            mem(READ | WRITE | EXEC, ACC_EXECUTE, h),
            Mem::Violation as u32
        );
    }

    #[test]
    fn guard_and_watch() {
        let rw = COMMITTED | READ | WRITE;
        assert_eq!(mem(rw | GUARD, ACC_READ, 0), Mem::Guard as u32);
        assert_eq!(
            mem(rw | GUARD, ACC_WRITE, input::SIGSTACK),
            Mem::WriteRecheck as u32
        );
        assert_eq!(
            mem(rw | GUARD, ACC_READ, input::SIGSTACK),
            Mem::Violation as u32
        );
        assert_eq!(mem(rw | WRITEWATCH, ACC_WRITE, 0), Mem::Watch as u32);
        assert_eq!(
            mem(rw | WRITEWATCH, ACC_WRITE, input::VM_4K),
            Mem::WatchVm4k as u32
        );
        // write exceptions only for executable+writable watched pages
        assert_eq!(
            mem(rw | WRITEWATCH, ACC_WRITE, input::WRITE_EXC),
            Mem::Watch as u32
        );
        assert_eq!(
            mem(RWX | WRITEWATCH, ACC_WRITE, input::WRITE_EXC | input::VM_4K),
            Mem::ExecWrite as u32
        );
        assert_eq!(mem(rw, ACC_READ, 0), Mem::Violation as u32);
        assert_eq!(mem(rw, ACC_WRITE, 0), Mem::WriteRecheck as u32);
    }

    #[test]
    fn livelock_after_64_flips_at_one_pc() {
        let mut ll = Livelock::default();
        let h = input::HOST_WX;
        let mut fired = 0;
        for i in 0..200 {
            let r = memory(
                RWX,
                if i % 2 == 0 { ACC_WRITE } else { ACC_EXECUTE },
                h,
                0x4000,
                0x4010,
                &mut ll,
            );
            if r & LIVELOCK != 0 {
                fired += 1;
                assert_eq!(i % 64, 0, "fires every 64 repeats after the first");
                // the flip is not done: the rest of the table decides (no watch: a recheck of
                // a write, a violation of an execute)
                let rest = if i % 2 == 0 {
                    Mem::WriteRecheck
                } else {
                    Mem::Violation
                };
                assert_eq!(r & 0xff, rest as u32);
            } else {
                assert!(matches!(Mem::from_u32(r), Some(Mem::WxToRw | Mem::WxToRx)));
            }
        }
        assert_eq!(fired, 3); // faults 64, 128, 192
        // another pc restarts the count
        assert_eq!(
            memory(RWX, ACC_WRITE, h, 0x4000, 0x4014, &mut ll),
            Mem::WxToRw as u32
        );
        assert_eq!(ll.count, 0);
    }

    #[test]
    fn livelock_counts_only_wx_candidates() {
        let mut ll = Livelock::default();
        for _ in 0..200 {
            // guard pages never reach the counter
            memory(
                RWX | GUARD,
                ACC_WRITE,
                input::HOST_WX,
                0x4000,
                0x4010,
                &mut ll,
            );
        }
        assert_eq!(ll, Livelock::default());
    }

    #[test]
    fn livelock_with_a_guard_verdict_keeps_the_flag() {
        // a watched RWX page faulting at one pc 64 times reports the live-lock and still
        // takes the watch rule
        let mut ll = Livelock::default();
        let mut last = 0;
        for _ in 0..65 {
            last = memory(
                RWX | WRITEWATCH,
                ACC_WRITE,
                input::HOST_WX,
                0x8000,
                0x8000,
                &mut ll,
            );
        }
        assert_eq!(last, Mem::Watch as u32 | LIVELOCK);
    }

    const BRK: u32 = 0xd420_0000;
    fn brk(imm: u32) -> u32 {
        BRK | imm << 5
    }

    #[test]
    fn breakpoints() {
        let t = |code, insn| trap(code, 0x1000, 0, insn);
        assert_eq!(
            t(TRAP_BRKPT, brk(0xf000)),
            (status::BREAKPOINT, 1, trapf::SKIP)
        );
        assert_eq!(
            t(TRAP_BRKPT, brk(0xf001)),
            (status::ASSERTION_FAILURE, 0, 0)
        );
        assert_eq!(
            t(TRAP_BRKPT, brk(0xf003)),
            (
                status::STACK_BUFFER_OVERRUN,
                1,
                trapf::NONCONTINUABLE | trapf::INFO0_X0 | trapf::RAISE_NOW
            )
        );
        assert_eq!(
            t(TRAP_BRKPT, brk(0xf004)),
            (status::INT_DIVIDE_BY_ZERO, 0, 0)
        );
        assert_eq!(
            t(TRAP_BRKPT, brk(0xf002)),
            (status::ILLEGAL_INSTRUCTION, 0, 0)
        );
        assert_eq!(t(TRAP_BRKPT, brk(0)), (status::ILLEGAL_INSTRUCTION, 0, 0));
        assert_eq!(t(TRAP_TRACE, 0), (status::SINGLE_STEP, 0, 0));
        assert_eq!(t(5, 0), (status::ILLEGAL_INSTRUCTION, 0, 0));
        // AArch32 or misaligned: Wine leaves the code 0
        assert_eq!(trap(TRAP_BRKPT, 0x1000, 0x10, brk(0xf000)), (0, 0, 0));
        assert_eq!(trap(TRAP_BRKPT, 0x1002, 0, brk(0xf000)), (0, 0, 0));
    }

    #[test]
    #[cfg(target_vendor = "apple")]
    fn macos_brk_with_si_code_0() {
        assert_eq!(
            trap(0, 0x1000, 0, brk(0xf000)),
            (status::BREAKPOINT, 1, trapf::SKIP)
        );
        // not a BRK: si_code 0 stays "other"
        assert_eq!(
            trap(0, 0x1000, 0, 0xd503_201f),
            (status::ILLEGAL_INSTRUCTION, 0, 0)
        );
        assert_eq!(
            trap(0, 0x1000, 0x10, brk(0xf000)),
            (status::ILLEGAL_INSTRUCTION, 0, 0)
        );
    }

    #[test]
    fn pack() {
        let p = pack_trap((status::BREAKPOINT, 1, trapf::SKIP));
        assert_eq!(p as u32, status::BREAKPOINT);
        assert_eq!((p >> 32) as u8, 1);
        assert_eq!((p >> 40) as u32, trapf::SKIP);
    }

    #[test]
    fn current_el() {
        assert_eq!(illegal(0x1000, 0, 0xd538_4240), 1); // mrs x0, CurrentEL
        assert_eq!(illegal(0x1000, 0, 0xd538_4253), 1 + 19);
        assert_eq!(illegal(0x1000, 0, 0xd538_425f), 32); // xzr
        assert_eq!(illegal(0x1000, 0x10, 0xd538_4240), 0);
        assert_eq!(illegal(0x1001, 0, 0xd538_4240), 0);
        assert_eq!(illegal(0x1000, 0, 0xd538_4260), 0); // another system register
        assert_eq!(illegal(0x1000, 0, 0), 0);
    }

    #[test]
    fn fpe_codes() {
        use fpe_status::*;
        let f = FPE_CODES;
        assert_eq!(fpe(f[0]), FLT_DIVIDE_BY_ZERO);
        assert_eq!(fpe(f[1]), FLT_OVERFLOW);
        assert_eq!(fpe(f[2]), FLT_UNDERFLOW);
        assert_eq!(fpe(f[3]), FLT_INEXACT_RESULT);
        assert_eq!(fpe(f[4]), FLT_INVALID_OPERATION);
        assert_eq!(fpe(f[5]), ARRAY_BOUNDS_EXCEEDED);
        assert_eq!(fpe(f[6]), status::INT_DIVIDE_BY_ZERO);
        assert_eq!(fpe(f[7]), INT_OVERFLOW);
        assert_eq!(fpe(0), FLT_INVALID_OPERATION);
        // only the low 16 bits count
        assert_eq!(fpe(0x10000 | f[6]), status::INT_DIVIDE_BY_ZERO);
    }
}
