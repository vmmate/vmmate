// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K6 slice 2: the stage order of the host fault handlers (docs/designs/k6-threads-signals.md §4.2).
//!
//! ntdll.so's SIGSEGV/SIGBUS, SIGILL, SIGTRAP and SIGFPE handlers become one call to
//! [`vmm_fault_dispatch`]: the order of the stages (the emulator's hook first, Wine's memory
//! rules, the emulator again for what Wine left unresolved, a fault inside a syscall, the
//! exception) and the exception record are decided here. Each stage that touches Wine's state is
//! a C callback ([`Ops`]): no Rust code reads Wine's structures.
//!
//! Verify mode: the handler runs Wine's own C order, recording every stage it called, the record
//! it passed and what the stage returned ([`Trace`]); [`vmm_fault_replay`] then runs this
//! dispatcher against that recording (each stage answers what it answered for Wine) and reports
//! the first difference (a different stage, or a different record). The replay runs before the
//! exception is raised, so it also covers faults that never return.
//!
//! Everything here is async-signal-safe: no locks, no allocation.

use core::ffi::c_void;

use super::rules;

/// `EXCEPTION_RECORD` (the Windows 64-bit layout: 152 bytes; the C glue asserts it).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExceptionRecord {
    pub code: u32,
    pub flags: u32,
    pub record: u64,
    pub address: u64,
    pub nparams: u32,
    pub _pad: u32,
    pub info: [u64; 15],
}

/// EXCEPTION_NONCONTINUABLE.
pub const NONCONTINUABLE: u32 = 1;

/// The fault's inputs, gathered by the handler from siginfo and the ucontext (`struct
/// vmm_fault_in`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FaultIn {
    pub sig: i32,
    pub si_code: i32,
    pub addr: u64,
    pub pc: u64,
    pub pstate: u64,
    pub esr: u64,
    pub x0: u64,
}

/// Host signal numbers (Darwin; Linux where they differ).
pub mod sig {
    pub const SIGILL: i32 = 4;
    pub const SIGTRAP: i32 = 5;
    pub const SIGFPE: i32 = 8;
    #[cfg(target_vendor = "apple")]
    pub const SIGBUS: i32 = 10;
    #[cfg(not(target_vendor = "apple"))]
    pub const SIGBUS: i32 = 7;
    pub const SIGSEGV: i32 = 11;
}

/// Stages (the C callbacks), as recorded in a [`Trace`].
pub mod stage {
    /// The emulator's hook before Wine (WINE_EMU_FAULT_FIRST): 1 handled.
    pub const EMU_FIRST: u32 = 1;
    /// `virtual_handle_fault`: its NTSTATUS (0 resolved); it may change the record.
    pub const HANDLE_FAULT: u32 = 2;
    /// The emulator's hook after Wine (WINE_EMU_FAULT_UNRESOLVED): 1 handled.
    pub const EMU_UNRESOLVED: u32 = 3;
    /// `handle_syscall_fault` (with the foreign-thread report): 1 handled.
    pub const SYSCALL_FAULT: u32 = 4;
    /// `foreign_thread_fault` (no TEB: report and die): 1 handled.
    pub const FOREIGN: u32 = 5;
    /// `setup_exception` (address = pc, foreign thread, save, raise).
    pub const RAISE: u32 = 6;
    /// The trap path's raise: save the context, apply the [`super::rules::trapf`] flags, raise.
    pub const RAISE_TRAP: u32 = 7;
    /// Emulate `mrs xN, CurrentEL`: xN = 0 (N = 31 xzr), pc + 4.
    pub const EMULATE_MRS: u32 = 8;
}

/// The C callbacks (`struct vmm_fault_ops`). `cx` is the handler's own state (signal, siginfo,
/// ucontext); `rec` points to the record being built.
#[repr(C)]
pub struct Ops {
    pub size: u32,
    pub emulator:
        unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord, stage: u32) -> u32,
    pub handle_fault: unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord) -> u32,
    pub syscall_fault: unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord) -> u32,
    pub foreign: unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord) -> u32,
    pub raise: unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord),
    pub raise_trap: unsafe extern "C" fn(cx: *mut c_void, rec: *mut ExceptionRecord, flags: u32),
    pub emulate_mrs: unsafe extern "C" fn(cx: *mut c_void, reg: u32),
}

/// What the dispatcher needs from a stage executor: the C table, or a replay.
pub trait Stages {
    /// `first`: WINE_EMU_FAULT_FIRST (no record), else UNRESOLVED with `rec`.
    fn emulator(&mut self, rec: &mut ExceptionRecord, first: bool) -> bool;
    fn handle_fault(&mut self, rec: &mut ExceptionRecord) -> u32;
    fn syscall_fault(&mut self, rec: &mut ExceptionRecord) -> bool;
    fn foreign(&mut self, rec: &mut ExceptionRecord) -> bool;
    fn raise(&mut self, rec: &mut ExceptionRecord);
    fn raise_trap(&mut self, rec: &mut ExceptionRecord, flags: u32);
    fn emulate_mrs(&mut self, reg: u32);
}

/// The instruction word at pc, read only when `need` (the caller's contract makes it readable).
///
/// # Safety
/// When `need`, 4 bytes at `pc` are readable.
unsafe fn insn(pc: u64, need: bool) -> u32 {
    if need {
        // SAFETY: caller contract.
        unsafe { core::ptr::read_volatile(pc as *const u32) }
    } else {
        0
    }
}

/// The stage order. `insn_at` reads the instruction at pc (only for a BRK or a SIGILL in A64
/// state; see [`rules::trap_needs_insn`]).
pub fn dispatch<S: Stages>(f: &FaultIn, s: &mut S, insn_at: impl Fn(u64, bool) -> u32) {
    let mut rec = ExceptionRecord::default();
    if s.emulator(&mut rec, true) {
        return;
    }
    match f.sig {
        sig::SIGSEGV | sig::SIGBUS => {
            rec.nparams = 2;
            rec.info[0] = rules::access(f.esr) as u64;
            rec.info[1] = f.addr;
            rec.address = f.pc; // the W^X live-lock rule keys on it
            if s.handle_fault(&mut rec) == 0 {
                return;
            }
            if s.emulator(&mut rec, false) || s.syscall_fault(&mut rec) {
                return;
            }
            s.raise(&mut rec);
        }
        sig::SIGILL => {
            let w = insn_at(f.pc, rules::ill_needs_insn(f.pc, f.pstate));
            let emulate = rules::illegal(f.pc, f.pstate, w);
            if emulate != 0 {
                s.emulate_mrs(emulate - 1);
                return;
            }
            rec.code = rules::status::ILLEGAL_INSTRUCTION;
            rec.address = f.pc;
            s.raise(&mut rec);
        }
        sig::SIGTRAP => {
            rec.address = f.pc;
            rec.code = rules::status::BREAKPOINT;
            if s.foreign(&mut rec) {
                return;
            }
            let w = insn_at(f.pc, rules::trap_needs_insn(f.si_code, f.pc, f.pstate));
            let (code, nparams, flags) = rules::trap(f.si_code, f.pc, f.pstate, w);
            rec.code = code;
            rec.nparams = nparams;
            if flags & rules::trapf::NONCONTINUABLE != 0 {
                rec.flags = NONCONTINUABLE;
            }
            if flags & rules::trapf::INFO0_X0 != 0 {
                rec.info[0] = f.x0;
            }
            s.raise_trap(&mut rec, flags);
        }
        sig::SIGFPE => {
            rec.code = rules::fpe(f.si_code);
            rec.address = f.pc;
            s.raise(&mut rec);
        }
        _ => {}
    }
}

/// The C table as [`Stages`].
struct Ffi<'a> {
    ops: &'a Ops,
    cx: *mut c_void,
}

impl Stages for Ffi<'_> {
    fn emulator(&mut self, rec: &mut ExceptionRecord, first: bool) -> bool {
        let r = if first {
            core::ptr::null_mut()
        } else {
            rec as *mut _
        };
        // SAFETY: the C table's contract (vmm_fault_dispatch).
        unsafe { (self.ops.emulator)(self.cx, r, if first { 0 } else { 1 }) != 0 }
    }
    fn handle_fault(&mut self, rec: &mut ExceptionRecord) -> u32 {
        // SAFETY: as above.
        unsafe { (self.ops.handle_fault)(self.cx, rec) }
    }
    fn syscall_fault(&mut self, rec: &mut ExceptionRecord) -> bool {
        // SAFETY: as above.
        unsafe { (self.ops.syscall_fault)(self.cx, rec) != 0 }
    }
    fn foreign(&mut self, rec: &mut ExceptionRecord) -> bool {
        // SAFETY: as above.
        unsafe { (self.ops.foreign)(self.cx, rec) != 0 }
    }
    fn raise(&mut self, rec: &mut ExceptionRecord) {
        // SAFETY: as above.
        unsafe { (self.ops.raise)(self.cx, rec) }
    }
    fn raise_trap(&mut self, rec: &mut ExceptionRecord, flags: u32) {
        // SAFETY: as above.
        unsafe { (self.ops.raise_trap)(self.cx, rec, flags) }
    }
    fn emulate_mrs(&mut self, reg: u32) {
        // SAFETY: as above.
        unsafe { (self.ops.emulate_mrs)(self.cx, reg) }
    }
}

/// The handlers' entry (VMMATE_NT_FAULT=1): runs the stages of the fault `f` through `ops`.
///
/// # Safety
/// `f` and `ops` are valid; every callback may be called with `cx` and a record that lives for
/// the call. `f.pc` is the faulting thread's pc: for a BRK (TRAP_BRKPT, or si_code 0 on macOS)
/// or a SIGILL in AArch64 state at an aligned pc, 4 bytes are readable there.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_dispatch(f: *const FaultIn, ops: *const Ops, cx: *mut c_void) {
    // SAFETY: caller contract.
    let (f, ops) = unsafe { (&*f, &*ops) };
    if (ops.size as usize) < core::mem::size_of::<Ops>() {
        return; // an older glue: never reached (the header and the crate ship together)
    }
    let mut s = Ffi { ops, cx };
    // SAFETY: caller contract (the readable instruction).
    dispatch(f, &mut s, |pc, need| unsafe { insn(pc, need) });
}

/// The part of a record a stage sees (`struct vmm_fault_fp`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fp {
    pub code: u32,
    pub flags: u32,
    pub nparams: u32,
    pub _pad: u32,
    pub address: u64,
    pub info: [u64; 3],
}

impl Fp {
    pub fn of(r: &ExceptionRecord) -> Fp {
        Fp {
            code: r.code,
            flags: r.flags,
            nparams: r.nparams,
            _pad: 0,
            address: r.address,
            info: [r.info[0], r.info[1], r.info[2]],
        }
    }
    fn apply(&self, r: &mut ExceptionRecord) {
        r.code = self.code;
        r.flags = self.flags;
        r.nparams = self.nparams;
        r.address = self.address;
        r.info[..3].copy_from_slice(&self.info);
    }
}

/// One stage Wine's order called (`struct vmm_fault_event`): the record before and after it,
/// and its result (for RAISE_TRAP the flags, for EMULATE_MRS the register).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub stage: u32,
    pub result: u32,
    pub before: Fp,
    pub after: Fp,
}

pub const TRACE_EVENTS: usize = 8;

/// The stages of one fault in Wine's order (`struct vmm_fault_trace`); zeroed by the handler.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Trace {
    pub n: u32,
    pub _pad: u32,
    pub ev: [Event; TRACE_EVENTS],
}

/// Verify mode, before a stage: records it and the record it gets; returns its slot (or
/// [`TRACE_EVENTS`] when full: then the replay reports a difference).
///
/// # Safety
/// `t` is valid; `rec` is null or a valid record.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_trace_begin(
    t: *mut Trace,
    stage: u32,
    rec: *const ExceptionRecord,
) -> u32 {
    // SAFETY: caller contract.
    let (t, rec) = unsafe { (&mut *t, rec.as_ref()) };
    let i = t.n as usize;
    if i >= TRACE_EVENTS {
        t.n = TRACE_EVENTS as u32 + 1; // overflow marker
        return TRACE_EVENTS as u32;
    }
    let fp = rec.map(Fp::of).unwrap_or_default();
    t.ev[i] = Event {
        stage,
        result: 0,
        before: fp,
        after: fp,
    };
    t.n += 1;
    i as u32
}

/// Verify mode, after a stage: its result and the record it left.
///
/// # Safety
/// As [`vmm_fault_trace_begin`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_trace_end(
    t: *mut Trace,
    slot: u32,
    result: u32,
    rec: *const ExceptionRecord,
) {
    // SAFETY: caller contract.
    let (t, rec) = unsafe { (&mut *t, rec.as_ref()) };
    if let Some(e) = t.ev.get_mut(slot as usize) {
        e.result = result;
        if let Some(r) = rec {
            e.after = Fp::of(r);
        }
    }
}

/// Plays a recorded trace back to the dispatcher.
pub struct Replay<'a> {
    pub t: &'a Trace,
    pub pos: usize,
    /// 1 + the index of the first event that differed (0: none so far)
    pub diff: u32,
}

impl Replay<'_> {
    /// The next recorded event, when it is `stage` with record `rec`; else marks the difference.
    fn next(&mut self, stage: u32, rec: Option<&ExceptionRecord>) -> Option<Event> {
        if self.diff != 0 {
            return None;
        }
        let n = (self.t.n as usize).min(TRACE_EVENTS);
        let e = (self.pos < n).then(|| self.t.ev[self.pos]);
        self.pos += 1;
        match e {
            Some(e) if e.stage == stage && rec.map(Fp::of).unwrap_or_default() == e.before => {
                Some(e)
            }
            _ => {
                self.diff = self.pos as u32;
                None
            }
        }
    }
}

impl Stages for Replay<'_> {
    fn emulator(&mut self, rec: &mut ExceptionRecord, first: bool) -> bool {
        let (st, r) = if first {
            (stage::EMU_FIRST, None)
        } else {
            (stage::EMU_UNRESOLVED, Some(&*rec))
        };
        match self.next(st, r) {
            Some(e) => {
                if !first {
                    e.after.apply(rec);
                }
                e.result != 0
            }
            None => true, // stop here
        }
    }
    fn handle_fault(&mut self, rec: &mut ExceptionRecord) -> u32 {
        match self.next(stage::HANDLE_FAULT, Some(rec)) {
            Some(e) => {
                e.after.apply(rec);
                e.result
            }
            None => 0,
        }
    }
    fn syscall_fault(&mut self, rec: &mut ExceptionRecord) -> bool {
        match self.next(stage::SYSCALL_FAULT, Some(rec)) {
            Some(e) => {
                e.after.apply(rec);
                e.result != 0
            }
            None => true,
        }
    }
    fn foreign(&mut self, rec: &mut ExceptionRecord) -> bool {
        match self.next(stage::FOREIGN, Some(rec)) {
            Some(e) => e.result != 0,
            None => true,
        }
    }
    fn raise(&mut self, rec: &mut ExceptionRecord) {
        self.next(stage::RAISE, Some(rec));
    }
    fn raise_trap(&mut self, rec: &mut ExceptionRecord, flags: u32) {
        if let Some(e) = self.next(stage::RAISE_TRAP, Some(rec))
            && e.result != flags
        {
            self.diff = self.pos as u32;
        }
    }
    fn emulate_mrs(&mut self, reg: u32) {
        if let Some(e) = self.next(stage::EMULATE_MRS, None)
            && e.result != reg
        {
            self.diff = self.pos as u32;
        }
    }
}

/// Replays `t` against the dispatcher: 0 when it called the same stages with the same records
/// and ended where Wine ended, else 1 + the index of the first differing stage.
pub fn replay(f: &FaultIn, t: &Trace, insn_at: impl Fn(u64, bool) -> u32) -> u32 {
    let mut r = Replay { t, pos: 0, diff: 0 };
    dispatch(f, &mut r, insn_at);
    if r.diff == 0 && r.pos != t.n as usize {
        r.diff = r.pos as u32 + 1;
    }
    r.diff
}

/// Verify mode: compares the dispatcher with Wine's order recorded in `t`, before the fault is
/// carried out (a difference is counted and logged as a `dispatch` mismatch: stage word, Wine's
/// stage then Rust's position). Returns 0 when equal.
///
/// # Safety
/// `f` and `t` are valid; `f.pc` as in [`vmm_fault_dispatch`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_replay(f: *const FaultIn, t: *const Trace) -> u32 {
    // SAFETY: caller contract.
    let (f, t) = unsafe { (&*f, &*t) };
    // SAFETY: caller contract (the readable instruction).
    let d = replay(f, t, |pc, need| unsafe { insn(pc, need) });
    if d != 0 {
        let i = (d as usize - 1).min(TRACE_EVENTS - 1);
        let wine = (f.sig as u64) << 32 | t.ev[i].stage as u64;
        super::vmm_fault_mismatch(super::KIND_DISPATCH, wine, d as u64);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted executor: each stage answers from `answers` (stage, result) in order and
    /// records the calls.
    #[derive(Default)]
    struct Script {
        answers: [(u32, u32); 8],
        calls: [(u32, Fp); 8],
        n: usize,
        status_code: u32,
    }

    impl Script {
        fn new(a: &[(u32, u32)]) -> Script {
            let mut s = Script::default();
            s.answers[..a.len()].copy_from_slice(a);
            s
        }
        fn call(&mut self, st: u32, rec: &ExceptionRecord) -> u32 {
            self.calls[self.n] = (st, Fp::of(rec));
            let r = self
                .answers
                .iter()
                .find(|a| a.0 == st)
                .map(|a| a.1)
                .unwrap_or(0);
            self.n += 1;
            r
        }
        fn stages(&self) -> std::vec::Vec<u32> {
            self.calls[..self.n].iter().map(|c| c.0).collect()
        }
    }

    impl Stages for Script {
        fn emulator(&mut self, rec: &mut ExceptionRecord, first: bool) -> bool {
            let st = if first {
                stage::EMU_FIRST
            } else {
                stage::EMU_UNRESOLVED
            };
            self.call(st, rec) != 0
        }
        fn handle_fault(&mut self, rec: &mut ExceptionRecord) -> u32 {
            let r = self.call(stage::HANDLE_FAULT, rec);
            rec.code = if r == 0 { 0 } else { self.status_code };
            r
        }
        fn syscall_fault(&mut self, rec: &mut ExceptionRecord) -> bool {
            self.call(stage::SYSCALL_FAULT, rec) != 0
        }
        fn foreign(&mut self, rec: &mut ExceptionRecord) -> bool {
            self.call(stage::FOREIGN, rec) != 0
        }
        fn raise(&mut self, rec: &mut ExceptionRecord) {
            self.call(stage::RAISE, rec);
        }
        fn raise_trap(&mut self, rec: &mut ExceptionRecord, flags: u32) {
            let mut r = *rec;
            r.flags |= flags << 8; // the flags into the recorded fingerprint
            self.call(stage::RAISE_TRAP, &r);
        }
        fn emulate_mrs(&mut self, reg: u32) {
            let r = ExceptionRecord {
                code: reg,
                ..Default::default()
            };
            self.call(stage::EMULATE_MRS, &r);
        }
    }

    fn segv(addr: u64, esr: u64) -> FaultIn {
        FaultIn {
            sig: sig::SIGSEGV,
            addr,
            pc: 0x1000,
            esr,
            ..Default::default()
        }
    }
    const AV: u32 = 0xC000_0005;
    const NOINSN: fn(u64, bool) -> u32 = |_, need| {
        assert!(!need, "instruction read");
        0
    };

    #[test]
    fn emulator_first_always_runs_first_and_can_take_any_fault() {
        for s in [
            sig::SIGSEGV,
            sig::SIGBUS,
            sig::SIGILL,
            sig::SIGTRAP,
            sig::SIGFPE,
        ] {
            let mut x = Script::new(&[(stage::EMU_FIRST, 1)]);
            dispatch(
                &FaultIn {
                    sig: s,
                    ..Default::default()
                },
                &mut x,
                NOINSN,
            );
            assert_eq!(x.stages(), [stage::EMU_FIRST], "signal {s}");
        }
    }

    #[test]
    fn resolved_memory_fault_stops_after_wine() {
        let mut x = Script::new(&[(stage::HANDLE_FAULT, 0)]);
        dispatch(&segv(0x5000, 0x9200_0046), &mut x, NOINSN);
        assert_eq!(x.stages(), [stage::EMU_FIRST, stage::HANDLE_FAULT]);
        // the record Wine's rules get: write access, the address, pc
        let fp = x.calls[1].1;
        assert_eq!(
            (fp.nparams, fp.info[0], fp.info[1], fp.address),
            (2, 1, 0x5000, 0x1000)
        );
    }

    #[test]
    fn unresolved_memory_fault_order() {
        let mut x = Script::new(&[(stage::HANDLE_FAULT, AV)]);
        x.status_code = AV;
        dispatch(&segv(0x10, 0x9200_0006), &mut x, NOINSN);
        assert_eq!(
            x.stages(),
            [
                stage::EMU_FIRST,
                stage::HANDLE_FAULT,
                stage::EMU_UNRESOLVED,
                stage::SYSCALL_FAULT,
                stage::RAISE
            ]
        );
        // the emulator's second look and the raise see Wine's status
        assert_eq!(x.calls[2].1.code, AV);
        assert_eq!(x.calls[4].1.code, AV);
        assert_eq!(x.calls[4].1.info[0], 0); // read
        // the emulator or the syscall path can take it
        for st in [stage::EMU_UNRESOLVED, stage::SYSCALL_FAULT] {
            let mut x = Script::new(&[(stage::HANDLE_FAULT, AV), (st, 1)]);
            dispatch(&segv(0x10, 0), &mut x, NOINSN);
            assert_eq!(*x.stages().last().unwrap(), st);
        }
    }

    #[test]
    fn trap_paths() {
        // single step: never reads pc (review K6 slice 1)
        let mut x = Script::default();
        let f = FaultIn {
            sig: sig::SIGTRAP,
            si_code: rules::TRAP_TRACE,
            pc: 8,
            ..Default::default()
        };
        dispatch(&f, &mut x, NOINSN);
        assert_eq!(
            x.stages(),
            [stage::EMU_FIRST, stage::FOREIGN, stage::RAISE_TRAP]
        );
        assert_eq!(x.calls[1].1.code, rules::status::BREAKPOINT);
        assert_eq!(x.calls[2].1.code, rules::status::SINGLE_STEP);
        // __fastfail: x0 into info[0], non-continuable, raised at once
        let f = FaultIn {
            sig: sig::SIGTRAP,
            si_code: rules::TRAP_BRKPT,
            pc: 0x2000,
            x0: 7,
            ..Default::default()
        };
        let mut x = Script::default();
        dispatch(&f, &mut x, |pc, need| {
            assert!(need && pc == 0x2000);
            0xd420_0000 | 0xf003 << 5
        });
        let fp = x.calls[2].1;
        assert_eq!(fp.code, rules::status::STACK_BUFFER_OVERRUN);
        assert_eq!((fp.nparams, fp.info[0]), (1, 7));
        let fl = rules::trapf::NONCONTINUABLE | rules::trapf::INFO0_X0 | rules::trapf::RAISE_NOW;
        assert_eq!(fp.flags, NONCONTINUABLE | fl << 8);
        // a thread without a TEB stops at the foreign check
        let mut x = Script::new(&[(stage::FOREIGN, 1)]);
        dispatch(
            &FaultIn {
                sig: sig::SIGTRAP,
                ..Default::default()
            },
            &mut x,
            |_, _| 0,
        );
        assert_eq!(x.stages(), [stage::EMU_FIRST, stage::FOREIGN]);
    }

    #[test]
    fn ill_and_fpe() {
        let mut x = Script::default();
        let f = FaultIn {
            sig: sig::SIGILL,
            pc: 0x3000,
            ..Default::default()
        };
        dispatch(&f, &mut x, |_, need| if need { 0xd538_4245 } else { 0 });
        assert_eq!(x.stages(), [stage::EMU_FIRST, stage::EMULATE_MRS]);
        assert_eq!(x.calls[1].1.code, 5);
        let mut x = Script::default();
        dispatch(&f, &mut x, |_, _| 0);
        assert_eq!(
            x.calls[1],
            (
                stage::RAISE,
                Fp {
                    code: rules::status::ILLEGAL_INSTRUCTION,
                    address: 0x3000,
                    ..Default::default()
                }
            )
        );
        // AArch32 (WoW): never reads
        let f = FaultIn {
            sig: sig::SIGILL,
            pc: 0x3000,
            pstate: 0x10,
            ..Default::default()
        };
        let mut x = Script::default();
        dispatch(&f, &mut x, NOINSN);
        assert_eq!(x.stages(), [stage::EMU_FIRST, stage::RAISE]);
        let mut x = Script::default();
        let f = FaultIn {
            sig: sig::SIGFPE,
            si_code: 7,
            pc: 4,
            ..Default::default()
        };
        dispatch(&f, &mut x, NOINSN);
        assert_eq!(x.calls[1].1.code, rules::fpe(7));
    }

    /// A trace as Wine's C order would record it.
    fn trace(ev: &[(u32, u32, Fp, Fp)]) -> Trace {
        let mut t = Trace::default();
        for (i, e) in ev.iter().enumerate() {
            t.ev[i] = Event {
                stage: e.0,
                result: e.1,
                before: e.2,
                after: e.3,
            };
        }
        t.n = ev.len() as u32;
        t
    }

    #[test]
    fn replay_accepts_wines_order_and_reports_differences() {
        let f = segv(0x10, 0x9200_0006);
        let rec = Fp {
            nparams: 2,
            info: [0, 0x10, 0],
            address: 0x1000,
            ..Default::default()
        };
        let after = Fp { code: AV, ..rec };
        let z = Fp::default();
        let good = trace(&[
            (stage::EMU_FIRST, 0, z, z),
            (stage::HANDLE_FAULT, AV, rec, after),
            (stage::EMU_UNRESOLVED, 0, after, after),
            (stage::SYSCALL_FAULT, 0, after, after),
            (stage::RAISE, 0, after, after),
        ]);
        assert_eq!(replay(&f, &good, NOINSN), 0);
        // Wine stopped at the syscall stage: Rust must too
        let mut t = good;
        t.ev[3].result = 1;
        t.n = 4;
        assert_eq!(replay(&f, &t, NOINSN), 0);
        // a different record at Wine's rules (a different access kind)
        let mut t = good;
        t.ev[1].before.info[0] = 1;
        assert_eq!(replay(&f, &t, NOINSN), 2);
        // Wine skipped the emulator's second look: a different stage
        let t = trace(&[
            (stage::EMU_FIRST, 0, z, z),
            (stage::HANDLE_FAULT, AV, rec, after),
            (stage::SYSCALL_FAULT, 0, after, after),
            (stage::RAISE, 0, after, after),
        ]);
        assert_eq!(replay(&f, &t, NOINSN), 3);
        // Wine did more than Rust
        let mut t = good;
        t.ev[5] = t.ev[4];
        t.n = 6;
        assert_eq!(replay(&f, &t, NOINSN), 6);
        // an overflowing trace never compares equal
        let mut t = good;
        t.n = TRACE_EVENTS as u32 + 1;
        assert_ne!(replay(&f, &t, NOINSN), 0);
    }

    #[test]
    fn trace_entries_record_before_and_after() {
        let mut t = Trace::default();
        let mut r = ExceptionRecord {
            nparams: 2,
            address: 9,
            ..Default::default()
        };
        // SAFETY: valid pointers.
        unsafe {
            let i = vmm_fault_trace_begin(&mut t, stage::HANDLE_FAULT, &r);
            r.code = AV;
            vmm_fault_trace_end(&mut t, i, AV, &r);
            let j = vmm_fault_trace_begin(&mut t, stage::EMU_FIRST, core::ptr::null());
            vmm_fault_trace_end(&mut t, j, 0, core::ptr::null());
        }
        assert_eq!(t.n, 2);
        assert_eq!(t.ev[0].before.code, 0);
        assert_eq!(t.ev[0].after.code, AV);
        assert_eq!(t.ev[1].before, Fp::default());
        for _ in 0..TRACE_EVENTS {
            // SAFETY: valid pointers.
            unsafe { vmm_fault_trace_begin(&mut t, 1, core::ptr::null()) };
        }
        assert_eq!(t.n, TRACE_EVENTS as u32 + 1);
    }

    #[test]
    fn record_layout_is_windows() {
        assert_eq!(core::mem::size_of::<ExceptionRecord>(), 152);
        assert_eq!(core::mem::offset_of!(ExceptionRecord, address), 16);
        assert_eq!(core::mem::offset_of!(ExceptionRecord, nparams), 24);
        assert_eq!(core::mem::offset_of!(ExceptionRecord, info), 32);
        assert_eq!(core::mem::size_of::<Fp>(), 48);
        assert_eq!(core::mem::size_of::<Event>(), 104);
        assert_eq!(core::mem::size_of::<Trace>(), 8 + 104 * TRACE_EVENTS);
        assert_eq!(core::mem::size_of::<FaultIn>(), 48);
    }
}
