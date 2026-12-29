//! Unmasked x86 floating-point exceptions (audit D4): #XM for SSE and #MF for x87.
//!
//! Every decision is made here: the mode a thread runs in ([`mode`]), which MXCSR flags an SSE
//! instruction leaves and whether it faults ([`sse_outcome`]), when an x87 exception is pending
//! ([`x87_pending`], [`x87_es`]) and the Windows exception record of each fault ([`xm_record`],
//! [`mf_record`]). The interpreter raises both faults (interp.rs, x87.rs); generated code never
//! does, it leaves for the interpreter while [`mode`] is not [`Mode::Masked`].
//!
//! The x86 rules were measured on a CPU (AMD EPYC, plan X86-ABI-3-D4 section 3):
//! - #XM is a fault at the instruction: the destination, EFLAGS and memory are unchanged. The
//!   pre-computation classes (invalid, denormal, zero-divide) are ORed over all lanes; when one
//!   of them is unmasked only those flags are set. Otherwise the post-computation flags
//!   (overflow, underflow, precision) of all lanes are set too and the fault is taken when one
//!   of them is unmasked. A flag that was already set never faults.
//! - #MF is deferred: the raising instruction sets its flag, ES and B and finishes, and the
//!   fault is taken at the next waiting x87 instruction, FWAIT or MMX instruction.
//!
//! The Windows records follow Wine and ReactOS (real Windows unverified): see [`xm_record`] and
//! [`mf_record`].
//!
//! The switch is `jit::Config::fp_exceptions` (VMMATE_X86_FP_EXCEPTIONS), on by default (=0 turns
//! it off). The
//! interpreter has no `Config`, so the switch reaches it as [`CpuState::fpx`].

use crate::CpuState;
use std::sync::atomic::{AtomicU32, Ordering};

/// `jit::Config::fp_exceptions`, and [`CpuState::fpx`] as a byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Switch {
    /// No unmasked exception is delivered: the masked response always
    /// (VMMATE_X86_FP_EXCEPTIONS=0).
    Off = 0,
    /// Delivered; by hardware traps where the host has the enables, else by the interpreter
    /// (the default).
    #[default]
    On = 1,
    /// Delivered by the interpreter on every host (VMMATE_X86_FP_EXCEPTIONS=interp).
    Interp = 2,
}

impl Switch {
    /// The switch for the value of VMMATE_X86_FP_EXCEPTIONS: on unless it is exactly 0.
    pub fn from_env(v: Option<&str>) -> Switch {
        match v {
            Some("0") => Switch::Off,
            Some("interp") => Switch::Interp,
            _ => Switch::On,
        }
    }
}

/// How a thread's float code runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing can be delivered: generated code as without the switch.
    Masked,
    /// Generated code under these FPCR trap enables (a subset of [`FPCR_IOE`], [`FPCR_DZE`]
    /// and [`FPCR_OFE`]); a trap re-runs its instruction in the interpreter.
    Hw(u32),
    /// The interpreter runs every instruction.
    Interp,
}

/// MXCSR and x87 status flags, and (shifted left by 7) MXCSR's masks.
pub const IE: u32 = 1;
pub const DE: u32 = 2;
pub const ZE: u32 = 4;
pub const OE: u32 = 8;
pub const UE: u32 = 0x10;
pub const PE: u32 = 0x20;
/// The classes detected before an operation computes.
pub const PRE: u32 = IE | DE | ZE;
/// The x87 status word's stack fault, error summary and busy bits.
pub const SW_SF: u32 = 0x40;
pub const SW_ES: u32 = 0x80;
pub const SW_B: u32 = 0x8000;

/// FPCR's trap enables.
pub const FPCR_IOE: u32 = 1 << 8;
pub const FPCR_DZE: u32 = 1 << 9;
pub const FPCR_OFE: u32 = 1 << 10;
pub const FPCR_UFE: u32 = 1 << 11;
pub const FPCR_IXE: u32 = 1 << 12;
pub const FPCR_IDE: u32 = 1 << 15;

pub const STATUS_FLOAT_DENORMAL_OPERAND: u32 = 0xc000_008d;
pub const STATUS_FLOAT_DIVIDE_BY_ZERO: u32 = 0xc000_008e;
pub const STATUS_FLOAT_INEXACT_RESULT: u32 = 0xc000_008f;
pub const STATUS_FLOAT_INVALID_OPERATION: u32 = 0xc000_0090;
pub const STATUS_FLOAT_OVERFLOW: u32 = 0xc000_0091;
pub const STATUS_FLOAT_STACK_CHECK: u32 = 0xc000_0092;
pub const STATUS_FLOAT_UNDERFLOW: u32 = 0xc000_0093;
pub const STATUS_FLOAT_MULTIPLE_FAULTS: u32 = 0xc000_02b4;
pub const STATUS_FLOAT_MULTIPLE_TRAPS: u32 = 0xc000_02b5;

/// The exception classes `mxcsr` leaves unmasked, as flag bits.
pub fn sse_unmasked(mxcsr: u32) -> u32 {
    !(mxcsr >> 7) & 0x3f
}

/// The exception classes the control word of `cw_sw` (`CpuState::x87_cw_sw`) leaves unmasked.
pub fn x87_unmasked(cw_sw: u32) -> u32 {
    !cw_sw & 0x3f
}

/// The status word of `cw_sw` has a flag set that its control word does not mask.
pub fn x87_pending(cw_sw: u32) -> bool {
    (cw_sw >> 16) & x87_unmasked(cw_sw) != 0
}

/// `cw_sw` with ES and B as its flags and masks make them: what FLDCW, FLDENV, FRSTOR, FXRSTOR
/// and XRSTOR leave, whatever the loaded image said.
pub fn x87_es(cw_sw: u32) -> u32 {
    let clear = cw_sw & !((SW_ES | SW_B) << 16);
    if x87_pending(cw_sw) {
        clear | (SW_ES | SW_B) << 16
    } else {
        clear
    }
}

/// The FPCR enable of each flag class.
fn enables_for(classes: u32) -> u32 {
    let mut e = 0;
    for (class, enable) in [
        (IE, FPCR_IOE),
        (DE, FPCR_IDE),
        (ZE, FPCR_DZE),
        (OE, FPCR_OFE),
        (UE, FPCR_UFE),
        (PE, FPCR_IXE),
    ] {
        if classes & class != 0 {
            e |= enable;
        }
    }
    e
}

/// The mode of a thread with this state on a host whose FPCR keeps the enables `host`
/// ([`host_enables`]).
///
/// Masked: the switch is off, or MXCSR masks every class and no x87 exception is pending (an
/// unmasked control word alone changes nothing: x87 code tests the masks per instruction and
/// only the interpreter raises). Hw: MXCSR unmasks only invalid, zero-divide or overflow,
/// the host has their enables and the switch is not `interp`. Interp: everything else, and
/// always while an x87 exception is pending, which the next waiting instruction must deliver.
pub fn mode(c: &CpuState, host: u32) -> Mode {
    if c.fpx == Switch::Off as u8 {
        return Mode::Masked;
    }
    if x87_pending(c.x87_cw_sw) {
        return Mode::Interp;
    }
    let un = sse_unmasked(c.mxcsr);
    if un == 0 {
        return Mode::Masked;
    }
    let want = enables_for(un);
    if c.fpx == Switch::On as u8 && un & !(IE | ZE | OE) == 0 && want & !host == 0 {
        Mode::Hw(want)
    } else {
        Mode::Interp
    }
}

/// The thread's instructions run in the interpreter now. [`Mode::Hw`] counts too until
/// generated code runs under the enables (the hardware path, not in this pass).
pub fn interp_now(c: &CpuState) -> bool {
    c.fpx != Switch::Off as u8 && mode(c, 0) != Mode::Masked
}

/// Clears this thread's live FPCR trap enables, if any: the first thing our own signal handlers
/// do. A handler that interrupts generated code inherits the guest's
/// enables; a float exception in it, or in a handler it chains to, then traps no more, whatever
/// signals its mask blocks. The interrupted context keeps its own FPCR (sigreturn restores it).
/// FEAT_AFP's FIZ, AH and NEP (bits 0..2, jit::Config::afp; RES0 before M4) are cleared the
/// same way: a handler's Rust or C code must not run with x86's NaN rules, flushed inputs or
/// scalar results that keep the upper lanes.
/// An MRS and a test when none is set; async-signal-safe.
pub fn clear_trap_enables() {
    let all = (FPCR_IOE | FPCR_DZE | FPCR_OFE | FPCR_UFE | FPCR_IXE | FPCR_IDE) as u64 | 7;
    let v: u64;
    // SAFETY: reads this thread's FPCR.
    unsafe { std::arch::asm!("mrs {v}, fpcr", v = out(reg) v, options(nomem, nostack)) };
    if v & all != 0 {
        // SAFETY: the same FPCR with the trap enables clear; no float instruction depends on
        // them here.
        unsafe { std::arch::asm!("msr fpcr, {v}", v = in(reg) v & !all, options(nomem, nostack)) };
    }
}

/// The FPCR trap enables this host keeps. They are IMPLEMENTATION DEFINED per class and read
/// as zero where absent, so each is written and read back, once per process; qemu has none.
pub fn host_enables() -> u32 {
    static HOST: AtomicU32 = AtomicU32::new(u32::MAX);
    let v = HOST.load(Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    let mut got = 0;
    for enable in [FPCR_IOE, FPCR_DZE, FPCR_OFE, FPCR_UFE, FPCR_IXE, FPCR_IDE] {
        let back: u64;
        // SAFETY: this thread's FPCR is written with one more enable, read and put back; no
        // float instruction runs in between, so nothing can trap.
        unsafe {
            std::arch::asm!(
                "mrs {old}, fpcr",
                "orr {new}, {old}, {m}",
                "msr fpcr, {new}",
                "mrs {back}, fpcr",
                "msr fpcr, {old}",
                m = in(reg) enable as u64, old = out(reg) _, new = out(reg) _,
                back = out(reg) back, options(nomem, nostack))
        };
        got |= back as u32 & enable;
    }
    HOST.store(got, Ordering::Relaxed);
    got
}

/// What an SSE instruction that raised `raised` (the flags of all its lanes, by the unmasked
/// rules) does under `mxcsr`: the flags it sets and whether it faults.
pub fn sse_outcome(mxcsr: u32, raised: u32) -> (u32, bool) {
    let un = sse_unmasked(mxcsr);
    let raised = raised & 0x3f;
    if raised & PRE & un != 0 {
        (raised & PRE, true)
    } else {
        (raised, raised & un != 0)
    }
}

/// The Windows exception record of a float fault, as far as it differs per fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// ExceptionCode.
    pub status: u32,
    /// ExceptionAddress.
    pub address: u64,
    /// NumberParameters; ExceptionInformation is `[0, mxcsr]` when 2.
    pub params: u8,
    /// ExceptionInformation[1].
    pub mxcsr: u32,
}

/// The record of #XM at `rip` for MXCSR `mxcsr` (flags already set by the fault).
///
/// 64-bit code gets the status of the first unmasked flag in the order invalid, denormal,
/// zero-divide, overflow, underflow, precision; a denormal operand is
/// STATUS_FLOAT_INVALID_OPERATION, as ReactOS says Windows reports it. WoW64 code gets
/// STATUS_FLOAT_MULTIPLE_TRAPS for the pre-computation classes and
/// STATUS_FLOAT_MULTIPLE_FAULTS for the others. Both carry two parameters, 0 and MXCSR.
pub fn xm_record(mxcsr: u32, rip: u64, wow: bool) -> Record {
    let hit = mxcsr & sse_unmasked(mxcsr);
    let status = if wow {
        if hit & PRE != 0 || hit == 0 {
            STATUS_FLOAT_MULTIPLE_TRAPS
        } else {
            STATUS_FLOAT_MULTIPLE_FAULTS
        }
    } else if hit & (IE | DE) != 0 || hit == 0 {
        STATUS_FLOAT_INVALID_OPERATION
    } else if hit & ZE != 0 {
        STATUS_FLOAT_DIVIDE_BY_ZERO
    } else if hit & OE != 0 {
        STATUS_FLOAT_OVERFLOW
    } else if hit & UE != 0 {
        STATUS_FLOAT_UNDERFLOW
    } else {
        STATUS_FLOAT_INEXACT_RESULT
    };
    Record {
        status,
        address: rip,
        params: 2,
        mxcsr,
    }
}

/// The record of #MF taken at `rip` (the waiting instruction) for the x87 words `cw_sw` and the
/// raising instruction's address `fip`.
///
/// The status is that of the first unmasked flag in the order invalid (STATUS_FLOAT_STACK_CHECK
/// with the stack-fault bit), denormal, zero-divide, overflow, underflow, precision, as Wine's
/// `get_fpu_code`; no parameters. ExceptionAddress is FIP in 32-bit code and RIP in 64-bit
/// code, as Wine reports them.
pub fn mf_record(cw_sw: u32, fip: u64, rip: u64, wow: bool) -> Record {
    let sw = cw_sw >> 16;
    let hit = sw & x87_unmasked(cw_sw);
    let status = if hit & IE != 0 {
        if sw & SW_SF != 0 {
            STATUS_FLOAT_STACK_CHECK
        } else {
            STATUS_FLOAT_INVALID_OPERATION
        }
    } else if hit & DE != 0 {
        STATUS_FLOAT_DENORMAL_OPERAND
    } else if hit & ZE != 0 {
        STATUS_FLOAT_DIVIDE_BY_ZERO
    } else if hit & OE != 0 {
        STATUS_FLOAT_OVERFLOW
    } else if hit & UE != 0 {
        STATUS_FLOAT_UNDERFLOW
    } else if hit & PE != 0 {
        STATUS_FLOAT_INEXACT_RESULT
    } else {
        STATUS_FLOAT_INVALID_OPERATION
    };
    Record {
        status,
        address: if wow { fip } else { rip },
        params: 0,
        mxcsr: 0,
    }
}

/// [`interp_now`] on a host whose FPCR keeps the enables `host` (jit::hw_enables): a thread in
/// [`Mode::Hw`] runs generated code under its trap enables (jit::fpcr_stub; a trap re-runs its
/// instruction in the interpreter), every other unmasked or pending state in the interpreter.
pub fn interp_now_on(c: &CpuState, host: u32) -> bool {
    c.fpx != Switch::Off as u8 && mode(c, host) == Mode::Interp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(fpx: Switch, mxcsr: u32, cw: u32, sw: u32) -> CpuState {
        let mut c = CpuState::new();
        c.fpx = fpx as u8;
        c.mxcsr = mxcsr;
        c.x87_cw_sw = cw | sw << 16;
        c
    }

    #[test]
    fn switch_from_env() {
        assert_eq!(Switch::from_env(None), Switch::On);
        assert_eq!(Switch::from_env(Some("")), Switch::On);
        assert_eq!(Switch::from_env(Some("off")), Switch::On);
        assert_eq!(Switch::default(), Switch::On);
        assert_eq!(Switch::from_env(Some("0")), Switch::Off);
        assert_eq!(Switch::from_env(Some("1")), Switch::On);
        assert_eq!(Switch::from_env(Some("interp")), Switch::Interp);
    }

    #[test]
    fn mode_follows_switch_masks_and_host() {
        let all = FPCR_IOE | FPCR_DZE | FPCR_OFE | FPCR_UFE | FPCR_IXE | FPCR_IDE;
        assert_eq!(
            mode(&state(Switch::Off, 0x1d80, 0x37b, 0x84), all),
            Mode::Masked
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1f80, 0x37f, 0), all),
            Mode::Masked
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1fbf, 0x37b, 0), all),
            Mode::Masked
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1d80, 0x37f, 0), all),
            Mode::Hw(FPCR_DZE)
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1900, 0x37f, 0), all),
            Mode::Hw(FPCR_IOE | FPCR_DZE | FPCR_OFE)
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1900, 0x37f, 0), FPCR_IOE | FPCR_DZE),
            Mode::Interp
        );
        assert_eq!(mode(&state(Switch::On, 0x1d80, 0x37f, 0), 0), Mode::Interp);
        assert_eq!(
            mode(&state(Switch::Interp, 0x1d80, 0x37f, 0), all),
            Mode::Interp
        );
        for unmasked in [0x1e80, 0x1780, 0x0f80] {
            assert_eq!(
                mode(&state(Switch::On, unmasked, 0x37f, 0), all),
                Mode::Interp
            );
        }
        assert_eq!(
            mode(&state(Switch::On, 0x1f80, 0x37b, 0x84), all),
            Mode::Interp
        );
        assert_eq!(
            mode(&state(Switch::On, 0x1f80, 0x37f, 0x04), all),
            Mode::Masked
        );
        assert!(interp_now(&state(Switch::On, 0x1d80, 0x37f, 0)));
        assert!(!interp_now(&state(Switch::Off, 0x1d80, 0x37f, 0)));
        assert!(!interp_now(&state(Switch::On, 0x1f80, 0x37b, 0)));
    }

    #[test]
    fn host_enables_is_stable_and_within_the_enables() {
        let h = host_enables();
        assert_eq!(h, host_enables());
        assert_eq!(
            h & !(FPCR_IOE | FPCR_DZE | FPCR_OFE | FPCR_UFE | FPCR_IXE | FPCR_IDE),
            0
        );
    }

    /// The measured cases: MXCSR before, the flags
    /// the instruction raises by the unmasked rules, MXCSR in the fault's context (or after).
    #[test]
    fn sse_outcome_matches_the_cpu() {
        for (mx, raised, want, fault) in [
            (0x1f80, ZE, 0x1f84, false),
            (0x1d80, ZE, 0x1d84, true),
            (0x1dbf, ZE, 0x1dbf, true),
            (0x1f00, IE, 0x1f01, true),
            (0x1d80, IE, 0x1d81, false),
            (0x0f80, PE, 0x0fa0, true),
            (0x1900, PE, 0x1920, false),
            (0x1b80, OE | PE, 0x1ba8, true),
            (0x1780, UE, 0x1790, true),
            (0x8f80, UE | PE, 0x8fb0, true),
            (0x1d80, IE | ZE | PE, 0x1d85, true),
            (0x1f00, IE | ZE | PE, 0x1f05, true),
            (0x0f80, IE | ZE | PE, 0x0fa5, true),
            (0x1f80, IE | ZE | PE, 0x1fa5, false),
            (0x1b80, OE | PE | DE, 0x1baa, true),
            (0x1780, OE | UE | PE, 0x17b8, true),
            (0x1e80, DE | ZE, 0x1e86, true),
            (0x1d84, 0, 0x1d84, false),
        ] {
            let (set, f) = sse_outcome(mx, raised);
            assert_eq!(
                (mx | set, f),
                (want, fault),
                "mxcsr {mx:#x} raised {raised:#x}"
            );
        }
    }

    #[test]
    fn x87_es_follows_flags_and_masks() {
        assert!(x87_pending(0x0004_037b));
        assert!(!x87_pending(0x0004_037f));
        assert_eq!(x87_es(0x3804_037b), 0xb884_037b);
        assert_eq!(x87_es(0xb884_037f), 0x3804_037f);
        assert_eq!(x87_es(0x8080_037f), 0x0000_037f);
        assert_eq!(x87_es(0x0041_037e), 0x80c1_037e);
    }

    #[test]
    fn xm_records() {
        for (mx, x64, wow) in [
            (
                0x1f01,
                STATUS_FLOAT_INVALID_OPERATION,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
            (
                0x1e82,
                STATUS_FLOAT_INVALID_OPERATION,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
            (
                0x1d84,
                STATUS_FLOAT_DIVIDE_BY_ZERO,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
            (0x1ba8, STATUS_FLOAT_OVERFLOW, STATUS_FLOAT_MULTIPLE_FAULTS),
            (0x1790, STATUS_FLOAT_UNDERFLOW, STATUS_FLOAT_MULTIPLE_FAULTS),
            (
                0x0fa0,
                STATUS_FLOAT_INEXACT_RESULT,
                STATUS_FLOAT_MULTIPLE_FAULTS,
            ),
            (
                0x1dbf,
                STATUS_FLOAT_DIVIDE_BY_ZERO,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
            (
                0x1d85,
                STATUS_FLOAT_DIVIDE_BY_ZERO,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
            (
                0x1905,
                STATUS_FLOAT_INVALID_OPERATION,
                STATUS_FLOAT_MULTIPLE_TRAPS,
            ),
        ] {
            let want = |status| Record {
                status,
                address: 0x1234,
                params: 2,
                mxcsr: mx,
            };
            assert_eq!(xm_record(mx, 0x1234, false), want(x64), "x64 {mx:#x}");
            assert_eq!(xm_record(mx, 0x1234, true), want(wow), "wow {mx:#x}");
        }
    }

    #[test]
    fn mf_records() {
        for (cw, sw, status) in [
            (0x37e, 0xb881, STATUS_FLOAT_INVALID_OPERATION),
            (0x37e, 0x80c1, STATUS_FLOAT_STACK_CHECK),
            (0x37d, 0xb882, STATUS_FLOAT_DENORMAL_OPERAND),
            (0x37b, 0xb884, STATUS_FLOAT_DIVIDE_BY_ZERO),
            (0x377, 0xb888, STATUS_FLOAT_OVERFLOW),
            (0x36f, 0xb890, STATUS_FLOAT_UNDERFLOW),
            (0x35f, 0xbaa0, STATUS_FLOAT_INEXACT_RESULT),
            (0x37b, 0xb8a5, STATUS_FLOAT_DIVIDE_BY_ZERO),
            (0x37f, 0x0000, STATUS_FLOAT_INVALID_OPERATION),
        ] {
            let r = mf_record(cw | sw << 16, 0x1000, 0x1009, true);
            assert_eq!(
                (r.status, r.address, r.params),
                (status, 0x1000, 0),
                "wow {cw:#x} {sw:#x}"
            );
            let r = mf_record(cw | sw << 16, 0x1000, 0x1009, false);
            assert_eq!(
                (r.status, r.address, r.params),
                (status, 0x1009, 0),
                "x64 {cw:#x} {sw:#x}"
            );
        }
    }
}
