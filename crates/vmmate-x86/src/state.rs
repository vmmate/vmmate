//! Guest CPU state: one per guest thread. `#[repr(C)]` with fixed offsets: the JIT addresses
//! fields relative to the state pointer it keeps in a host register.

use crate::flags::FlagState;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// `CpuState::pending` byte 0 set by another thread that dropped translations
/// ([`CpuState::kick`]): leave generated code and look the code up again.
pub const PENDING_KICK: u8 = 3;
/// `CpuState::pending` byte 0 set by the suspend handler on a thread outside generated code
/// (in a native call or a wait): at its next block entry the run loop asks the host whether a
/// cross-process drain is due ([`crate::jit::CROSS_POINT`]).
pub const PENDING_CROSS: u8 = 4;
/// `CpuState::pending` byte set (to 1) while the emulator's own code outside generated code
/// holds the guest state here (the PE run loop and its transitions): a suspension is deferred
/// there as inside generated code (vmmate-xtajit's suspend.rs).
pub const PENDING_OWNED: usize = 2;
/// `CpuState::pending` byte set (to 1) by the fault handler while this thread's MXCSR.FTZ-alone
/// traps are throttled after a trap storm (jit/fault.rs `fp_trap_rate`): jit::fpcr_stub leaves
/// FPCR.IDE out until the run loop ends the throttle.
pub const PENDING_FP_THROTTLE: usize = 3;
/// Bytes 4..8 of `CpuState::pending`, one u32, with `jit::Config::native_fpcr` (audit A2): FPCR's
/// bits 8..24 (the trap enables, FZ16, RMode and FZ; `fpcr >> 8`) as generated code or native
/// code was last given them. jit::fpcr_stub and interp::fpcr_leave write it; the stub that takes
/// an inline ARM64EC call's return and interp::fpcr_enter compare FPCR with it to see what
/// native code changed. Only its own thread touches it. Not read at all without the switch,
/// so the PE side's setter may store [`FPCR_GIVEN_STALE`] there whatever the switch says.
pub const PENDING_FPCR: usize = 4;
/// The [`PENDING_FPCR`] word the hooked MXCSR setter leaves (pe/xtajit64.c; mirrored as
/// `XT_FPCR_GIVEN_STALE` in pe/xtajit_abi.h): native code changed MXCSR itself, which is
/// then the truth, and FPCR (which the setter does not write) is not to be folded into it.
/// A real word is 17 bits, so no FPCR compares equal to it.
pub const FPCR_GIVEN_STALE: u32 = u32::MAX;

/// x86-64 general purpose register numbers (encoding order).
pub mod reg {
    pub const RAX: usize = 0;
    pub const RCX: usize = 1;
    pub const RDX: usize = 2;
    pub const RBX: usize = 3;
    pub const RSP: usize = 4;
    pub const RBP: usize = 5;
    pub const RSI: usize = 6;
    pub const RDI: usize = 7;
    pub const R8: usize = 8;
    pub const R9: usize = 9;
    pub const R10: usize = 10;
    pub const R11: usize = 11;
    pub const R12: usize = 12;
    pub const R13: usize = 13;
    pub const R14: usize = 14;
    pub const R15: usize = 15;
}

/// RFLAGS bits.
pub mod fl {
    pub const CF: u64 = 1 << 0;
    pub const PF: u64 = 1 << 2;
    pub const AF: u64 = 1 << 4;
    pub const ZF: u64 = 1 << 6;
    pub const SF: u64 = 1 << 7;
    pub const TF: u64 = 1 << 8;
    pub const IF: u64 = 1 << 9;
    pub const DF: u64 = 1 << 10;
    pub const OF: u64 = 1 << 11;
    pub const AC: u64 = 1 << 18;
    pub const ID: u64 = 1 << 21;
    /// The six arithmetic status flags.
    pub const ARITH: u64 = CF | PF | AF | ZF | SF | OF;
}

/// Complete guest state of one x86-64 thread.
#[repr(C, align(16))]
#[derive(Clone, Debug)]
pub struct CpuState {
    pub gpr: [u64; 16],
    pub rip: u64,
    /// Lazily evaluated arithmetic flags (see [`crate::flags`]).
    pub flags: FlagState,
    pub fs_base: u64,
    pub gs_base: u64,
    pub mxcsr: u32,
    /// x87 control word (low 16 bits) and status word (high 16): only the control/status
    /// instructions exist so far (FNINIT, FLDCW, FNSTCW, FNSTSW, FNCLEX; CRT start-up code).
    pub x87_cw_sw: u32,
    /// Thread suspension (SuspendThread/GetThreadContext) at instruction boundaries: byte 0 is
    /// the request (1: a suspend signal arrived while emulating, stop at the next block entry;
    /// 2: at that safe point, the suspend is being delivered; [`PENDING_KICK`]: leave to the
    /// run loop, translations were dropped), byte 1 is set while the thread
    /// is inside the emulator, byte 2 ([`PENDING_OWNED`]) while the emulator's own code
    /// outside it holds the guest state. Generated code tests byte 0 at every block entry. Also keeps
    /// `xmm` 16-byte aligned within the struct.
    pub pending: u64,
    /// XMM registers as two little-endian 64-bit halves.
    pub xmm: [[u64; 2]; 16],
    /// Host stack pointer of the JIT's enter frame while generated code runs (0 outside):
    /// the guest-fault handler returns through it.
    pub host_sp: u64,
    /// Last guest page fault ([`crate::Fault::PageFault`]): the address, and
    /// `fault::WRITE`/`fault::EXEC` bits.
    pub fault_addr: u64,
    pub fault_info: u64,
    /// Non-zero: an i386 WoW64 thread. 1: running 32-bit code (CS 0x23); [`WOW_CODE64`]:
    /// running 64-bit code after a far transfer to CS 0x33 ("Heaven's gate"), interpreted.
    pub bits32: u64,
    /// `host_sp` saved while generated code is inside a native (ARM64EC) call made inline;
    /// non-zero means `RetToEntryThunk` may resume generated code directly.
    pub saved_sp: u64,
    /// The JIT's resume stub (entered by `RetToEntryThunk` with x28 = this state).
    pub resume: u64,
    /// The JIT's data area and return ring of the current run (restored on resume).
    pub jit_data: u64,
    pub jit_ring: u64,
    /// x87 register stack (control/status words are in `x87_cw_sw`).
    pub x87: crate::x87::X87,
    /// The upper halves (bits 128..255) of YMM0..15, as two little-endian 64-bit halves each
    /// (AVX; the low halves are `xmm`). Legacy SSE instructions leave them alone, VEX.128 ones
    /// zero their destination's, VZEROUPPER zeroes them all. Only the emulator keeps them:
    /// Wine's ARM64EC context conversion has no extended state (x86-emulator.md 10.24).
    pub ymmh: [[u64; 2]; 16],
    /// The x87 instruction pointer, data pointer and opcode (the escape byte's low three bits
    /// and the ModRM byte) of the last x87 instruction that raised an unmasked exception
    /// (audit D4; [`crate::fpx`]): FIP is the address a 32-bit #MF reports. A CPU updates them
    /// at every non-control x87 instruction; they are recorded here only when one raises.
    pub x87_fip: u64,
    pub x87_fdp: u64,
    pub x87_fop: u16,
    /// `jit::Config::fp_exceptions` ([`crate::fpx::Switch`] as a byte) for the interpreter,
    /// which has no `Config`: non-zero delivers unmasked #XM and #MF.
    pub fpx: u8,
    /// `jit::Config::simd_lower` for the interpreter (docs/designs/xlat-2x-plan.md 9): non-zero
    /// computes RCP/RSQRT as the lowered JIT code does ([`crate::simdl`]).
    pub simdl: u8,
    /// The fault registry slot this state was last registered in, plus one (0: none), so
    /// `jit::fault`'s per-run and per-helper-call paths find it without `pthread_self` and a
    /// probe (1.8 % of x264). A hint: valid only while that slot still names this
    /// state. (In the padding after `simdl`: the state's size is the ABI's.)
    pub fault_slot: u32,
    /// Non-zero once a `jit::Config::fence_lite` LFENCE or MFENCE left out the barrier an
    /// RDTSC after it in another block needs: the next RDTSC that does not
    /// directly follow a fence emits DMB ISH (and ISB before a plain read) and clears it.
    /// (In the padding after `fault_slot`: the state's size stays the ABI's, 976.)
    pub fence_owed: u8,
    pub _pad_parks: [u8; 3],
    /// Inline native calls generated code made (`jit::Config::cache_reclaim`: the ec_call
    /// stub counts each one before it leaves generated code), so a reclaimer that sees the
    /// thread out of generated code twice knows it did not come back in between.
    /// (In the padding after `fence_owed`: the size stays 976.)
    pub ec_parks: u32,
}

/// [`CpuState::fault_info`] bits.
pub mod fault {
    pub const WRITE: u64 = 1;
    pub const EXEC: u64 = 2;
    /// Bits 32..63: the NTSTATUS the host reported for the fault when it is not an access
    /// violation (a guard page: STATUS_GUARD_PAGE_VIOLATION; a full stack:
    /// STATUS_STACK_OVERFLOW); 0 = STATUS_ACCESS_VIOLATION.
    pub const STATUS_SHIFT: u32 = 32;
    /// A float fault (`Fault::SimdFp`, `Fault::X87Fp`; `XT_FAULT_FP` in pe/xtajit_abi.h):
    /// `fault_addr` is the record's ExceptionAddress, bits 8..9 here its NumberParameters and
    /// bits 32..63 MxCsr, its ExceptionInformation[1] ([`crate::fpx::Record`]).
    pub const FP: u64 = 4;
    pub const FP_PARAMS_SHIFT: u32 = 8;
    pub const FP_MXCSR_SHIFT: u32 = 32;
}

/// Byte offsets of [`CpuState`] fields, used by generated code.
pub mod off {
    pub const GPR: u32 = 0;
    pub const RIP: u32 = 128;
    pub const FLAGS_OP: u32 = 136;
    pub const FLAGS_RES: u32 = 144;
    pub const FLAGS_SRC1: u32 = 152;
    pub const FLAGS_SRC2: u32 = 160;
    pub const RFLAGS: u32 = 168;
    pub const FS_BASE: u32 = 176;
    pub const GS_BASE: u32 = 184;
    pub const MXCSR: u32 = 192;
    pub const X87_CW_SW: u32 = 196;
    pub const PENDING: u32 = 200;
    pub const XMM: u32 = 208;
    pub const HOST_SP: u32 = 208 + 16 * 16;
    pub const FAULT_ADDR: u32 = HOST_SP + 8;
    pub const FAULT_INFO: u32 = HOST_SP + 16;
    pub const SAVED_SP: u32 = HOST_SP + 32;
    pub const RESUME: u32 = HOST_SP + 40;
    pub const JIT_DATA: u32 = HOST_SP + 48;
    pub const JIT_RING: u32 = HOST_SP + 56;
    pub const BITS32: u32 = HOST_SP + 24;
    pub const X87: u32 = HOST_SP + 64;
    /// After `x87` (appended, so the offsets above and the PE side's ABI stay).
    pub const YMMH: u32 = 688;
    /// After `ymmh` (appended again: audit D4).
    pub const X87_FIP: u32 = 944;
    pub const X87_FDP: u32 = 952;
    pub const X87_FOP: u32 = 960;
    pub const FPX: u32 = 962;
    /// After `fault_slot` (968), in the padding: the size stays 976.
    pub const FENCE_OWED: u32 = 968;
    /// The padding's last word.
    pub const EC_PARKS: u32 = 972;
}

const _: () = {
    assert!(std::mem::offset_of!(CpuState, rip) == off::RIP as usize);
    assert!(std::mem::offset_of!(CpuState, flags) == off::FLAGS_OP as usize);
    assert!(std::mem::offset_of!(CpuState, fs_base) == off::FS_BASE as usize);
    assert!(std::mem::offset_of!(CpuState, gs_base) == off::GS_BASE as usize);
    assert!(std::mem::offset_of!(CpuState, mxcsr) == off::MXCSR as usize);
    assert!(std::mem::offset_of!(CpuState, x87_cw_sw) == off::X87_CW_SW as usize);
    assert!(std::mem::offset_of!(CpuState, pending) == off::PENDING as usize);
    assert!(std::mem::offset_of!(CpuState, xmm) == off::XMM as usize);
    assert!(std::mem::offset_of!(CpuState, host_sp) == off::HOST_SP as usize);
    assert!(std::mem::offset_of!(CpuState, fault_addr) == off::FAULT_ADDR as usize);
    assert!(std::mem::offset_of!(CpuState, fault_info) == off::FAULT_INFO as usize);
    assert!(std::mem::offset_of!(CpuState, saved_sp) == off::SAVED_SP as usize);
    assert!(std::mem::offset_of!(CpuState, resume) == off::RESUME as usize);
    assert!(std::mem::offset_of!(CpuState, jit_data) == off::JIT_DATA as usize);
    assert!(std::mem::offset_of!(CpuState, jit_ring) == off::JIT_RING as usize);
    assert!(std::mem::offset_of!(CpuState, bits32) == off::BITS32 as usize);
    assert!(std::mem::offset_of!(CpuState, x87) == off::X87 as usize);
    assert!(std::mem::offset_of!(CpuState, ymmh) == off::YMMH as usize);
    assert!(std::mem::offset_of!(CpuState, x87_fip) == off::X87_FIP as usize);
    assert!(std::mem::offset_of!(CpuState, x87_fdp) == off::X87_FDP as usize);
    assert!(std::mem::offset_of!(CpuState, x87_fop) == off::X87_FOP as usize);
    assert!(std::mem::offset_of!(CpuState, fpx) == off::FPX as usize);
    assert!(std::mem::offset_of!(CpuState, fence_owed) == off::FENCE_OWED as usize);
    assert!(std::mem::offset_of!(CpuState, ec_parks) == off::EC_PARKS as usize);
    assert!(std::mem::size_of::<CpuState>() == 976);
};

/// [`CpuState::bits32`] of a WoW64 thread running 64-bit code (CS 0x33).
pub const WOW_CODE64: u64 = 2;

impl Default for CpuState {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuState {
    pub const fn new() -> Self {
        CpuState {
            gpr: [0; 16],
            rip: 0,
            flags: FlagState::new(),
            fs_base: 0,
            gs_base: 0,
            mxcsr: 0x1f80,
            x87_cw_sw: 0x037f,
            pending: 0,
            xmm: [[0; 2]; 16],
            host_sp: 0,
            fault_addr: 0,
            fault_info: 0,
            bits32: 0,
            saved_sp: 0,
            resume: 0,
            jit_data: 0,
            jit_ring: 0,
            x87: crate::x87::X87::new(),
            ymmh: [[0; 2]; 16],
            x87_fip: 0,
            x87_fdp: 0,
            x87_fop: 0,
            fpx: 0,
            simdl: 0,
            fault_slot: 0,
            fence_owed: 0,
            _pad_parks: [0; 3],
            ec_parks: 0,
        }
    }

    /// The FPCR native code was last given ([`PENDING_FPCR`]: bits 8..24 of it); not a FPCR
    /// while [`CpuState::fpcr_given_stale`].
    pub fn fpcr_given(&self) -> u64 {
        // SAFETY: bytes 4..8 of `pending`, aligned for a u32 and written by this thread only.
        let v = unsafe {
            std::ptr::read_volatile((&raw const self.pending as *const u32).add(PENDING_FPCR / 4))
        };
        (v as u64) << 8
    }

    /// The word is [`FPCR_GIVEN_STALE`]: native code set MXCSR through the hooked setter, so
    /// FPCR says nothing about what it changed.
    pub fn fpcr_given_stale(&self) -> bool {
        // SAFETY: as fpcr_given.
        let v = unsafe {
            std::ptr::read_volatile((&raw const self.pending as *const u32).add(PENDING_FPCR / 4))
        };
        v == FPCR_GIVEN_STALE
    }

    /// Sets [`CpuState::fpcr_given`].
    pub fn set_fpcr_given(&mut self, fpcr: u64) {
        // SAFETY: as fpcr_given.
        unsafe {
            std::ptr::write_volatile(
                (&raw mut self.pending as *mut u32).add(PENDING_FPCR / 4),
                (fpcr >> 8) as u32 & 0x1_ffff,
            )
        }
    }

    /// Byte `k` of [`CpuState::pending`]. Single-byte accesses: this thread's signal handler
    /// may write the other byte at any point, so the word is never read-modified-written.
    pub fn pending_byte(&self, k: usize) -> u8 {
        // SAFETY: k < 8 bytes of our own field.
        unsafe { std::ptr::read_volatile((&raw const self.pending as *const u8).add(k & 7)) }
    }

    pub fn set_pending_byte(&mut self, k: usize, v: u8) {
        // SAFETY: as pending_byte.
        unsafe { std::ptr::write_volatile((&raw mut self.pending as *mut u8).add(k & 7), v) }
    }

    /// From another thread: make the thread running `cpu` leave generated code at its next
    /// block entry and look its code up again (pending byte 0: 0 -> [`PENDING_KICK`], never
    /// over a suspend request). Translations it may be looping in were dropped: a loop that
    /// branches to itself never goes through a slot that invalidation unlinks.
    ///
    /// # Safety
    /// `cpu` is a live thread's state.
    pub unsafe fn kick(cpu: *mut CpuState) {
        // SAFETY: byte 0 of `pending`, written by its own thread and by kicks, both atomically
        // or as single-byte stores.
        let b = unsafe { &*((&raw mut (*cpu).pending) as *const std::sync::atomic::AtomicU8) };
        let _ = b.compare_exchange(
            0,
            PENDING_KICK,
            std::sync::atomic::Ordering::Release,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Test hook: from another thread, store a suspend request on `cpu` (pending byte 0 = 1, Release).
    ///
    /// # Safety
    /// `cpu` is a live thread's state.
    #[doc(hidden)]
    pub unsafe fn request_suspend(cpu: *mut CpuState) {
        // SAFETY: byte 0 of `pending`, as in [`Self::kick`].
        let b = unsafe { &*((&raw mut (*cpu).pending) as *const std::sync::atomic::AtomicU8) };
        b.store(1, std::sync::atomic::Ordering::Release);
    }

    /// From this thread's signal handler: mark a suspension seen outside generated code
    /// (0 or a pending kick -> [`PENDING_CROSS`], which also looks the code up again; never
    /// over a suspend request).
    pub fn mark_cross(&mut self) {
        // SAFETY: as kick.
        let b = unsafe { &*((&raw mut self.pending) as *const std::sync::atomic::AtomicU8) };
        for from in [0, PENDING_KICK] {
            if b.compare_exchange(
                from,
                PENDING_CROSS,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
            {
                return;
            }
        }
    }

    /// The run loop saw request `v` (a kick or a cross mark): clear it, unless a suspend request
    /// replaced it meanwhile. True when it was cleared.
    pub fn take_pending(&mut self, v: u8) -> bool {
        // SAFETY: as kick.
        let b = unsafe { &*((&raw mut self.pending) as *const std::sync::atomic::AtomicU8) };
        b.compare_exchange(
            v,
            0,
            std::sync::atomic::Ordering::Acquire,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_ok()
    }

    /// Architectural RFLAGS (bit 1 always set).
    pub fn rflags(&self) -> u64 {
        self.flags.rflags() | 2
    }

    pub fn set_rflags(&mut self, v: u64) {
        self.flags.set_rflags(v & !2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pending-byte protocol: a kick never replaces a suspend request, a suspension
    /// outside generated code replaces a pending kick (it implies one), and the run loop's
    /// clear never drops a request that replaced what it saw.
    #[test]
    fn pending_requests() {
        let mut c = CpuState::new();
        // SAFETY: our own live state.
        unsafe { CpuState::kick(&raw mut c) };
        assert_eq!(c.pending_byte(0), PENDING_KICK);
        c.mark_cross();
        assert_eq!(c.pending_byte(0), PENDING_CROSS);
        assert!(!c.take_pending(PENDING_KICK));
        assert!(c.take_pending(PENDING_CROSS));
        assert_eq!(c.pending_byte(0), 0);
        c.set_pending_byte(0, 1);
        // SAFETY: as above.
        unsafe { CpuState::kick(&raw mut c) };
        c.mark_cross();
        assert_eq!(c.pending_byte(0), 1);
        c.set_pending_byte(0, 0);
        c.mark_cross();
        assert_eq!(c.pending_byte(0), PENDING_CROSS);
        // SAFETY: as above.
        unsafe { CpuState::kick(&raw mut c) };
        assert_eq!(c.pending_byte(0), PENDING_CROSS);
    }
}

/// A guest thread's debug registers DR0-DR3, DR6 and DR7 (hardware breakpoints, SDM vol. 3
/// ch. 17), as a value: what a context carries. The emulator keeps the live copy in a
/// [`DebugCell`] per thread, outside [`CpuState`] (generated code never reads them). While DR7
/// enables any memory breakpoint the thread runs one instruction at a time
/// ([`crate::jit::JitThread`], the trap flag's path), which checks them; DR7 = 0 costs
/// generated code nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DebugRegs {
    pub dr: [u64; 4],
    pub dr6: u64,
    pub dr7: u64,
}

/// DR6 with no condition: the reserved bits read as 1 (SDM 17.2.3).
pub const DR6_INIT: u64 = 0xffff_0ff0;
/// DR6.BS: the #DB came from the trap flag (single step), SDM 17.2.3.
pub const DR6_BS: u64 = 1 << 14;
/// EFLAGS.RF: the next instruction's execute breakpoints are suppressed (set by a debugger or
/// a handler before resuming at a breakpoint); cleared after that instruction.
pub const RF: u64 = 1 << 16;

/// A memory access of one instruction, for data breakpoints: (address, bytes, write).
pub type Access = (u64, u64, bool);

impl DebugRegs {
    /// Does DR7 enable any breakpoint the emulator checks (L0-3 / G0-3 with R/W execute,
    /// write or read/write)? R/W 10 (I/O, with CR4.DE) never fires in user mode: a DR7 that
    /// enables only such slots keeps the fast path.
    #[inline]
    pub fn active(&self) -> bool {
        (0..4).any(|n| self.enabled(n) && self.rw(n) != 2)
    }

    /// Only execute breakpoints enabled (no data ones).
    pub fn exec_only(&self) -> bool {
        (0..4).all(|n| !self.enabled(n) || self.rw(n) == 0 || self.rw(n) == 2)
    }

    fn enabled(&self, n: usize) -> bool {
        self.dr7 >> (2 * n) & 3 != 0
    }

    /// R/W bits of breakpoint `n`: 0 execute, 1 write, 2 I/O, 3 read or write.
    fn rw(&self, n: usize) -> u64 {
        self.dr7 >> (16 + 4 * n) & 3
    }

    /// LEN of breakpoint `n` in bytes (00: 1, 01: 2, 11: 4, 10: 8).
    fn len(&self, n: usize) -> u64 {
        [1, 2, 8, 4][(self.dr7 >> (18 + 4 * n) & 3) as usize]
    }

    /// The execute breakpoints at `rip` (DR6 B0-B3 bits; 0: none).
    pub fn exec_hits(&self, rip: u64) -> u64 {
        (0..4)
            .filter(|&n| self.enabled(n) && self.rw(n) == 0 && self.dr[n] == rip)
            .fold(0, |m, n| m | 1 << n)
    }

    /// The data breakpoints `accesses` hit (DR6 B0-B3 bits; 0: none). A breakpoint covers
    /// `len` bytes at its address rounded down to `len` (SDM 17.2.5); a write breakpoint
    /// fires on writes only, a read/write one on both.
    pub fn data_hits(&self, accesses: &[Access]) -> u64 {
        let mut m = 0;
        for n in 0..4 {
            let rw = self.rw(n);
            if !self.enabled(n) || !(rw == 1 || rw == 3) {
                continue;
            }
            let len = self.len(n);
            let lo = self.dr[n] & !(len - 1);
            for &(a, l, w) in accesses {
                if (w || rw == 3) && l != 0 && a < lo.wrapping_add(len) && lo < a.wrapping_add(l) {
                    m |= 1 << n;
                }
            }
        }
        m
    }
}

/// A thread's live debug registers, shared between its run loop and the code that loads and
/// stores its contexts (get/set context, a suspension's delivery in a signal handler at a run
/// loop safe point). Atomics, not a field of the run loop's `&mut` state: the delivery runs
/// while `JitThread::run` holds `&mut self` (a write through it was undefined behaviour under
/// noalias, and the compiler could keep DR7 in a register across the safe point, so a
/// SetThreadContext that set DR7 might never be seen).
///
/// Ordering: a store writes DR0-3 and DR6 first and DR7 (and the derived `active` flag) last
/// with Release; [`DebugCell::load`] reads DR7 with Acquire first, so a reader that sees the
/// new DR7 sees the addresses it came with. Writers are this thread's own context loads
/// (Wine applies a SetThreadContext from another thread on the target thread, in its suspend
/// handler) at safe points, never in the middle of the run loop's checks, so no reader
/// overlaps a store; a cross-thread store would still never pair a new DR7 with old
/// addresses after the Acquire.
#[derive(Debug, Default)]
pub struct DebugCell {
    dr: [AtomicU64; 4],
    dr6: AtomicU64,
    dr7: AtomicU64,
    /// [`DebugRegs::active`] of the stored DR7 (the run loop reads this once per dispatch).
    on: AtomicBool,
}

/// Set once the process logged that a guest enabled debug registers ([`DebugCell::store`]).
static DBG_LOGGED: AtomicBool = AtomicBool::new(false);

impl DebugCell {
    /// Are breakpoints the emulator checks enabled? One load (Acquire: pairs with
    /// [`DebugCell::store`]'s Release).
    #[inline]
    pub fn active(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// The registers as a context carries them.
    pub fn load(&self) -> DebugRegs {
        let dr7 = self.dr7.load(Ordering::Acquire);
        DebugRegs {
            dr: std::array::from_fn(|n| self.dr[n].load(Ordering::Relaxed)),
            dr6: self.dr6.load(Ordering::Relaxed),
            dr7,
        }
    }

    /// Load the registers from a context (CONTEXT_DEBUG_REGISTERS). Async-signal-safe (a
    /// suspension's delivery calls it in the signal handler): atomics and, once per process
    /// when a guest first enables breakpoints, one write(2) to stderr.
    pub fn store(&self, d: DebugRegs) {
        for n in 0..4 {
            self.dr[n].store(d.dr[n], Ordering::Relaxed);
        }
        self.dr6.store(d.dr6, Ordering::Relaxed);
        let on = d.active();
        self.dr7.store(d.dr7, Ordering::Release);
        self.on.store(on, Ordering::Release);
        if on && !DBG_LOGGED.swap(true, Ordering::Relaxed) {
            const MSG: &[u8] = b"vmmate-x86: a guest thread enabled debug registers (hardware \
breakpoints, DR7): it runs one instruction at a time, about 1000x slower, while they are set\n";
            // SAFETY: write(2) of a static buffer (async-signal-safe).
            unsafe { libc::write(2, MSG.as_ptr().cast(), MSG.len()) };
        }
    }

    /// Report a #DB: DR6's B0-B3 = `bits` and BS = `single_step`, replacing the previous
    /// exception's conditions. The hardware leaves B0-B3 and BS set until software clears
    /// them (SDM 17.2.3), but on Windows each exception reports its own causes only, so
    /// they replace the earlier ones here.
    pub fn report(&self, bits: u64, single_step: bool) {
        let bs = if single_step { DR6_BS } else { 0 };
        self.dr6
            .store(DR6_INIT | (bits & 0xf) | bs, Ordering::Relaxed);
    }
}
