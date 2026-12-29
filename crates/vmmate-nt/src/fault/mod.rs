// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K6, first slice: one place for the host fault rules (docs/designs/k6-threads-signals.md).
//!
//! ntdll.so's arm64 signal handlers and `virtual_handle_fault` (engine patch arm64ec/0014) split each
//! decision from its execution: they gather the inputs, ask a rule for a verdict and carry it
//! out. The rule comes from Rust ([`rules`]) or from Wine's C, per `VMMATE_NT_FAULT`:
//!
//! | value | rules used |
//! |---|---|
//! | unset, `0` | Wine's C (the default until the board says otherwise) |
//! | `1` | Rust |
//! | `verify` | both; Wine's verdict is used, a difference is logged ([`vmm_fault_mismatch`]) |
//!
//! `VMMATE_NT=0` or `VMMATE_NT_EXC=0` forces Wine's rules. Before ntdll.so installs its
//! table (the first moments of a process) Wine's rules apply.
//!
//! Every entry is async-signal-safe: no locks, no allocation, one `write(2)` for a message.

pub mod context;
pub mod dispatch;
pub mod kapc;
pub mod lsus;
pub mod rules;
pub mod settle;
pub mod suspend;
pub mod vmsig;
pub mod wwblock;

use core::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// 0 Wine's rules, 1 Rust's, 2 verify.
static MODE: AtomicU8 = AtomicU8::new(0);

pub const MODE_WINE: u8 = 0;
pub const MODE_RUST: u8 = 1;
pub const MODE_VERIFY: u8 = 2;

/// Parses `VMMATE_NT_FAULT`.
pub fn parse_mode(v: Option<&[u8]>) -> u8 {
    match v.map(crate::config::trim) {
        Some(b"1") => MODE_RUST,
        Some(v) if v.eq_ignore_ascii_case(b"on") => MODE_RUST,
        Some(v) if v.eq_ignore_ascii_case(b"verify") => MODE_VERIFY,
        _ => MODE_WINE,
    }
}

/// Called once from `vmm_nt_install` (table 0).
pub fn set_mode(m: u8) {
    MODE.store(m, Ordering::Relaxed);
}

/// Rule kinds for [`vmm_fault_mismatch`] and the counters.
pub const KIND_ACCESS: u32 = 0;
pub const KIND_MEM: u32 = 1;
pub const KIND_TRAP: u32 = 2;
pub const KIND_ILL: u32 = 3;
/// The stage order ([`dispatch`]): Wine's stage word (`sig << 32 | stage`), 1 + Rust's position.
pub const KIND_DISPATCH: u32 = 4;
/// The suspend/exit signal order ([`suspend`]): Wine's stage word (`sig << 32 | stage`), 1 +
/// Rust's position.
pub const KIND_SUSPEND: u32 = 5;
/// The thread context views ([`context`]): Wine's and Rust's bytes differ; `dir << 60 |
/// first differing offset << 16 | that byte` (offset 0xffff_ffff: the statuses).
pub const KIND_CONTEXT: u32 = 6;
const KINDS: usize = 7;
const KIND_NAMES: [&str; KINDS] = [
    "access", "memory", "trap", "illegal", "dispatch", "suspend", "context",
];

/// Verdicts that differed between Wine and Rust (verify mode), per kind.
pub static MISMATCHES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
/// Messages left for differences (the first 32 are logged).
static MISMATCH_LOG: AtomicU32 = AtomicU32::new(32);

/// The rule mode: 0 Wine, 1 Rust, 2 verify (both, Wine's verdict used).
/// kernel-diet `ctxfast`: 1 when ntdll may clobber x16/x17 returning to a context unwound to a call
/// (`ctxfast`, EXC family; on by default, kill switch `VMMATE_NT_OFF=ctxfast`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ctxfast_on() -> i32 {
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => 1,
        2 => 0,
        _ => {
            let on = crate::config().opted_in(b"ctxfast", crate::family::Family::Exc);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on as i32
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_fault_mode() -> u32 {
    MODE.load(Ordering::Relaxed) as u32
}

/// `ExceptionInformation[0]` (0 read, 1 write, 8 execute) of a fault with host ESR `esr`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fault_access(esr: u64) -> u32 {
    rules::access(esr)
}

/// The memory-fault verdict ([`rules::memory`]): `vprot` is the host page's `VPROT_*`, `err`
/// the access kind, `inp` the `VMM_FI_*` bits; `ll` the calling thread's three live-lock words
/// (last page, last pc, repeats). Writes the live-lock message itself.
///
/// # Safety
/// `ll` points to three `u64`s owned by the calling thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_mem(
    vprot: u32,
    err: u32,
    inp: u32,
    page: u64,
    pc: u64,
    ll: *mut u64,
) -> u32 {
    let mut tmp = rules::Livelock::default();
    let state = if ll.is_null() {
        &mut tmp
    } else {
        // SAFETY: caller contract; `Livelock` is three u64s, repr(C).
        unsafe { &mut *(ll as *mut rules::Livelock) }
    };
    let v = rules::memory(vprot, err, inp, page, pc, state);
    // MISMATCH-OS M7: the write-watch fault rate at 4 KiB too (the Rust VM's own counters run
    // only on 16 KiB hosts). One relaxed add to this thread's row of the counters file, if any.
    match v & 0xff {
        x if x == rules::Mem::Watch as u32 => {
            crate::stats::pseudo_add(crate::stats::pseudo::VM_WW_FAULTS, 1)
        }
        x if x == rules::Mem::WatchVm4k as u32 => {
            crate::stats::pseudo_add(crate::stats::pseudo::VM_WW_FAULTS_VM4K, 1)
        }
        _ => {}
    }
    // Rust mode only: in verify mode Wine's ERR already reports the live-lock (Wine's verdict
    // is the one used), and this line ignores WINEDEBUG
    if v & rules::LIVELOCK != 0 && MODE.load(Ordering::Relaxed) == MODE_RUST {
        crate::log::line(format_args!(
            "instruction at {pc:#x} writes its own 16K page {page:#x}: needs 4K pages (W^X)"
        ));
    }
    v
}

/// A SIGTRAP's exception ([`rules::trap`]): `code | nparams << 32 | flags << 40`. The
/// instruction at `pc` is read only when the thread runs AArch64 code at an aligned pc.
///
/// # Safety
/// `pc` is the faulting thread's pc: when [`rules::trap_needs_insn`] holds (a BRK), 4 bytes are
/// readable there (the instruction that trapped). A single step never reads pc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_trap(si_code: i32, pc: u64, pstate: u64) -> u64 {
    let insn = if rules::trap_needs_insn(si_code, pc, pstate) {
        // SAFETY: caller contract (the trapping instruction).
        unsafe { core::ptr::read_volatile(pc as *const u32) }
    } else {
        0
    };
    rules::pack_trap(rules::trap(si_code, pc, pstate, insn))
}

/// A SIGILL ([`rules::illegal`]): 0 raise EXCEPTION_ILLEGAL_INSTRUCTION, 1 + N emulate
/// `mrs xN, CurrentEL` (xN = 0, pc + 4; N = 31 is xzr).
///
/// # Safety
/// As [`vmm_fault_trap`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_fault_ill(pc: u64, pstate: u64) -> u32 {
    if !rules::ill_needs_insn(pc, pstate) {
        return 0;
    }
    // SAFETY: caller contract.
    let insn = unsafe { core::ptr::read_volatile(pc as *const u32) };
    rules::illegal(pc, pstate, insn)
}

/// Verify mode: Wine's verdict `wine` and Rust's `rust` for rule `kind` differ (Wine's is used).
/// Counted; the first 32 are logged on stderr.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fault_mismatch(kind: u32, wine: u64, rust: u64) {
    let k = (kind as usize).min(KINDS - 1);
    MISMATCHES[k].fetch_add(1, Ordering::Relaxed);
    // one of the remaining messages (a plain decrement could wrap below 0)
    let mut left = MISMATCH_LOG.load(Ordering::Relaxed);
    let mut take = false;
    while left > 0 {
        match MISMATCH_LOG.compare_exchange_weak(
            left,
            left - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                take = true;
                break;
            }
            Err(now) => left = now,
        }
    }
    if take {
        let args = format_args!(
            "fault rule mismatch: {} wine {wine:#x} rust {rust:#x} pid {}",
            KIND_NAMES[k],
            // SAFETY: getpid has no preconditions.
            unsafe { libc::getpid() }
        );
        crate::log::line(args);
        let fd = LOG_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            crate::log::line_to(fd, args);
        }
    }
}

/// `VMMATE_NT_FAULT_LOG`'s descriptor (-1: none).
static LOG_FD: AtomicI32 = AtomicI32::new(-1);

/// One line on stderr and in `VMMATE_NT_FAULT_LOG` (verify-mode notes other than mismatches).
pub fn note(args: core::fmt::Arguments) {
    crate::log::line(args);
    let fd = LOG_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        crate::log::line_to(fd, args);
    }
}

/// Opens `VMMATE_NT_FAULT_LOG` for appending (process set-up, not a signal handler).
pub fn open_log(path: &[u8]) {
    let mut p = [0u8; 1025];
    if path.is_empty() || path.len() >= p.len() {
        return;
    }
    p[..path.len()].copy_from_slice(path);
    // SAFETY: a NUL-terminated path on the stack.
    let fd = unsafe {
        libc::open(
            p.as_ptr().cast(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC,
            0o644,
        )
    };
    if fd >= 0 {
        LOG_FD.store(fd, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(parse_mode(None), MODE_WINE);
        assert_eq!(parse_mode(Some(b"0")), MODE_WINE);
        assert_eq!(parse_mode(Some(b"1")), MODE_RUST);
        assert_eq!(parse_mode(Some(b" on ")), MODE_RUST);
        assert_eq!(parse_mode(Some(b"Verify")), MODE_VERIFY);
        assert_eq!(parse_mode(Some(b"2")), MODE_WINE);
    }

    #[test]
    fn mem_entry_keeps_the_callers_livelock_words() {
        let mut ll = [0u64; 3];
        let rwx = rules::vprot::COMMITTED | rules::vprot::WRITE | rules::vprot::EXEC;
        for _ in 0..10 {
            // SAFETY: three live words.
            unsafe {
                vmm_fault_mem(
                    rwx,
                    rules::ACC_WRITE,
                    rules::input::HOST_WX,
                    0x4000,
                    0x4004,
                    ll.as_mut_ptr(),
                )
            };
        }
        assert_eq!(ll, [0x4000, 0x4004, 9]);
        // SAFETY: null is allowed (no state kept).
        let v = unsafe {
            vmm_fault_mem(
                rwx,
                rules::ACC_EXECUTE,
                rules::input::HOST_WX,
                0,
                0,
                core::ptr::null_mut(),
            )
        };
        assert_eq!(v, rules::Mem::WxToRx as u32);
    }

    #[test]
    fn trap_and_ill_read_the_instruction() {
        let brk: u32 = 0xd420_0000 | 0xf000 << 5;
        let mrs: u32 = 0xd538_4243; // mrs x3, CurrentEL
        let words = [brk, mrs];
        let pc = words.as_ptr() as u64;
        // SAFETY: both words are readable.
        unsafe {
            let t = vmm_fault_trap(rules::TRAP_BRKPT, pc, 0);
            assert_eq!(t as u32, rules::status::BREAKPOINT);
            assert_eq!(vmm_fault_ill(pc + 4, 0), 4);
            // AArch32: never read
            assert_eq!(vmm_fault_ill(1, 0x10), 0);
            assert_eq!(vmm_fault_trap(rules::TRAP_BRKPT, 2, 0x10), 0);
        }
    }

    #[test]
    fn single_step_never_reads_pc() {
        // pc 8 lies in __PAGEZERO / the null page: a read would fault (review K6 slice 1)
        // SAFETY: the contract holds by construction (no BRK si_code: pc is not read).
        unsafe {
            let t = vmm_fault_trap(rules::TRAP_TRACE, 8, 0);
            assert_eq!(t, rules::status::SINGLE_STEP as u64);
            let t = vmm_fault_trap(3, 8, 0);
            assert_eq!(t, rules::status::ILLEGAL_INSTRUCTION as u64);
        }
        assert!(!rules::trap_needs_insn(rules::TRAP_TRACE, 8, 0));
        assert!(rules::trap_needs_insn(rules::TRAP_BRKPT, 8, 0));
        assert_eq!(
            rules::trap_needs_insn(0, 8, 0),
            cfg!(target_vendor = "apple")
        );
        assert!(!rules::trap_needs_insn(rules::TRAP_BRKPT, 8, 0x10));
    }

    #[test]
    fn mismatches_are_counted() {
        let before = MISMATCHES[KIND_TRAP as usize].load(Ordering::Relaxed);
        vmm_fault_mismatch(KIND_TRAP, 1, 2);
        assert_eq!(
            MISMATCHES[KIND_TRAP as usize].load(Ordering::Relaxed),
            before + 1
        );
    }
}
