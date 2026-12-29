//! arm64 JIT: translates guest basic blocks to native code, chains them, and falls back to the
//! interpreter per instruction for anything it does not translate.
//!
//! Register convention inside generated code (see docs/designs/x86-emulator.md):
//! - x0..x15: guest RAX..R15 (pinned); v0..v15: guest XMM0..15 (pinned)
//! - x22..x25: lazy flags (op, res, src1, src2), mirroring `CpuState::flags`
//! - x28: `CpuState*`; x27: JIT data (FP constants + indirect-branch table)
//! - x29: return-address ring pointer (guest call/ret pairs map to host BL/RET)
//! - x19..x21, x26, x16, x17, v16..v31: scratch; x18 is never touched (macOS clobbers it)

pub mod a64;
pub mod ahead;
pub mod cache;
pub mod codeword;
pub mod coverage;
pub mod deferred;
pub mod exec;
pub mod fault;
pub mod funcseed;
mod hitindex;
pub(crate) mod host;
pub mod hostatomic;
pub mod hostscan;
pub(crate) mod hotprof;
pub mod ic;
pub mod lockprof;
#[cfg(target_arch = "aarch64")]
pub mod nanprobe;
pub mod native;
pub mod prelock;
pub mod probe;
pub mod profile;
pub mod smc;
pub mod spinwait;
pub mod stage;
pub(crate) mod statemap;
pub(crate) mod tc;
#[cfg(test)]
pub(crate) mod tc_fp;
#[doc(hidden)]
pub use tc::Ckpt as TcCkpt;
pub mod stalescan;
pub mod tcdry;
pub(crate) mod tcfile;
mod tier2;
mod translate;
pub mod tsoprobe;
pub mod unitrt;
pub mod xcopy;

pub use statemap::{STATEMAP_APPLIED, STATEMAP_CHECKED, set_check_mode as set_statemap_check};
#[cfg(feature = "test-hooks")]
pub use tier2::PROFILE_STEP_HOOK;
#[cfg(feature = "test-hooks")]
pub use tier2::tier2_test_charge_profile;
pub use tier2::{
    COUNT_NAMES as TIER2_COUNT_NAMES, GIVEUP_NAMES as TIER2_GIVEUP_NAMES, NO_LOOP as TIER2_NO_LOOP,
    T2_RET_JOIN, T2POLL_COVERED, T2POLL_LATCH, TIER2_COMPILE_REPS, TIER2_TEST_HOOK, Tier2Stats,
    step_in_window, tier2_counts, tier2_log, tier2_refusals, tier2_stats,
};
#[cfg(feature = "test-hooks")]
pub use tier2::{tier2_test_jit_dump, tier2_test_jit_dump_clear};
pub use translate::unit::{
    UNIT_BLOCKS, UNIT_INSTS_FORMED, UNIT_JOINS, UNIT_LOOPS, UNIT_REFUSED, UNITS_FORMED,
};
#[cfg(feature = "test-hooks")]
pub use translate::unit::{
    set_unit_fixup_reach, set_unit_host_max, set_unit_host_reach, set_unit_tail_dup,
};
pub use translate::{
    BLOCK_LONG, BLOCK_LONG_GIVEUP, BLOCK_REACH_GIVEUP, CALLINL_BIG_SITES, CALLINL_MISSES,
    CALLINL_SITES, CALLINL_UNIT_MISSES, CALLINL_UNIT_SITES, CALLINL_X87_SITES, DEFER_RETRIES,
    DEFER_RUNS, FALLSB_BACK, FALLSB_BLOCKS, FALLSB_CHURN, FALLSB_EXITS, FALLSB_INSTS,
    FALLSB_STEADY, IC_CALLINL_DEOPT_SLOTS_USED, IC_CALLINL_DEOPTS, IC_CALLINL_MISSES,
    IC_CALLINL_NOSLOT, IC_CALLINL_SITES, LOOP_STEADY, LOOP_STEADY_DROPPED, LOOP_STEADY_RETRIES,
    MADDKEEP_HITS, MMX_LOOP_HEADS, MMX_STEADY_HEADS, MMX_WARM_HEADS, MMXR_KEPT, MMXR_RETRIES,
    MMXV_HITS, MMXV_LOADS, MMXWB_DEFERRED, MMXWB_STORES, REGION_INSTS, REGION_NO_LOOP,
    REGION_OFF_IMAGE, REGION_PATHS, REGION_SIDE_EXITS, REGIONS, STATEMAP_EAGER,
    STATEMAP_EAGER_BLOCKS, STATEMAP_RETRIES, VRA_INPLACE, VRA_LOW_EVICTS, VRA_SPILLS,
    X87_F64_JOINS, X87_F64_ROLLBACKS, X87_F64_RUNS, X87_F64_SKIPS, X87_G1_INTS, X87_G1_RETRIES,
    X87_G1_RUNS, X87_NEON_FNSTSW, X87_NEON_JCC, X87_NEON_RETRIES, X87_NEON_SIDE_EXITS,
    X87_NEON_ZONE_ENTRIES, X87_NEON_ZONE_RUNS, X87_PC64_ENTRIES, X87_PC64_RUNS, X87_RANGE_ENTRIES,
    X87_SCREEN_RETRIES, X87_SCREEN_ROLLBACKS, X87_SCREEN_RUNS, X87_SCREEN_SKIPS, X87_SHORT_RUNS,
    X87_STATIC_FORWARD_DEOPTS, X87_STATIC_RETRIES, X87_STATIC_RUNS, X87_STATIC_SPILLS,
    X87_STATIC_STORES, X87_TBZ_REACH, YCACHE_LOOP_HEADS, YWB_KEPT, YWB_RETRIES,
};
#[cfg(feature = "test-hooks")]
pub use translate::{
    last_exhaust_slot0, pool_exhaust_fallbacks, set_block_host_max, set_force_pool_exhaust_at,
};

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Hasher for guest addresses (dispatcher lookups on every exit; SipHash cost ~20 ns there).
#[derive(Default)]
pub struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ b as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (v ^ (v >> 29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// Map keyed by guest address.
pub type AddrMap<V> = HashMap<u64, V, BuildHasherDefault<AddrHasher>>;
/// Set of guest addresses.
pub type AddrSet = HashSet<u64, BuildHasherDefault<AddrHasher>>;

use crate::decode::{self, Inst};
use crate::interp::{self, Fault};
use crate::state::{CpuState, off};
use crate::{Exit, flags};
use a64::{Asm, Cond, R};
use cache::CodeCache;

/// How x86's TSO memory ordering is provided on the weakly ordered host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tso {
    /// Plain loads/stores: correct for single-threaded code only.
    #[default]
    None,
    /// LDAPUR (RCpc acquire) loads + STLUR (release) stores (FEAT_LRCPC2).
    Rcpc,
    /// LDAR/STLR (RCsc) loads and stores.
    AcqRel,
    /// Plain accesses with DMB ISHLD after loads and DMB ISH before stores.
    Fence,
    /// Plain accesses: the host thread runs in Apple Silicon's hardware TSO mode
    /// ([`enable_hw_tso`], needs the cross-architecture entitlement).
    Hardware,
}

/// Switch the calling host thread to hardware TSO (x86-64 compatibility mode) with
/// `thread_set_x86_64_compat(1)` (libsystem_kernel, `mach/mach_traps.h`, macOS 26+; per thread,
/// not inherited). Works only in a process signed with the cross-architecture entitlement
/// (`com.apple.developer.cross-architecture-support[-unmanaged]` + provisioning profile); fails
/// with KERN_FAILURE otherwise, and the caller keeps software ordering. Looked up at run time so
/// the binary runs on systems without the call.
pub fn enable_hw_tso() -> bool {
    type SetCompat = unsafe extern "C" fn(libc::c_int) -> libc::c_int;
    // SAFETY: dlsym of a C function; called with the documented argument.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, c"thread_set_x86_64_compat".as_ptr());
        if f.is_null() {
            return false;
        }
        let f: SetCompat = std::mem::transmute(f);
        f(1) == 0
    }
}

/// [`Config::addr32_fold`]'s guard: host [4 GB, 4 GB + 64 KiB) reserved inaccessible for the
/// life of the process, so an i386 access whose register plus displacement (below 16 KiB)
/// passes 4 GB faults there instead of reaching whatever else could be mapped. Reserved at
/// the first call; false (and the fold stays off) when another mapping holds any of it. On
/// arm64 macOS the range usually lies below the map's lowest address (the kernel raises it to
/// the main image's start, 4 GB plus the ASLR slide), where nothing can ever be mapped: that
/// counts as reserved. Under Wine the loader (ASLR off) carries the guard itself: a segment
/// `VMM_A32GUARD` at 4 GB with maximum protection none (engine/build-arm64.sh), which
/// nothing can make accessible again; a single map entry covering the range with maximum
/// protection none counts as reserved too.
pub fn addr32_guard() -> bool {
    static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GUARD.get_or_init(|| {
        const AT: usize = 1 << 32;
        const LEN: usize = 64 << 10;
        #[cfg(target_os = "macos")]
        let ok = {
            unsafe extern "C" {
                static mach_task_self_: u32;
                fn mach_vm_allocate(task: u32, addr: *mut u64, size: u64, flags: i32) -> i32;
            }
            const KERN_INVALID_ADDRESS: i32 = 1;
            const KERN_NO_SPACE: i32 = 3;
            const PAGE: usize = 0x4000;
            // VM_FLAGS_FIXED (0): fails rather than replacing anything mapped there
            let fixed = |at: usize, len: usize| {
                let mut a = at as u64;
                // SAFETY: a fixed allocation that never overwrites; the task port is our own.
                unsafe { mach_vm_allocate(mach_task_self_, &mut a, len as u64, 0) }
            };
            match fixed(AT, LEN) {
                // SAFETY: the range just allocated, ours alone.
                0 => unsafe { libc::mprotect(AT as *mut libc::c_void, LEN, libc::PROT_NONE) == 0 },
                // below the lowest address up to the range's last page: all of it
                KERN_INVALID_ADDRESS => match fixed(AT + LEN - PAGE, PAGE) {
                    KERN_INVALID_ADDRESS => true,
                    0 => {
                        // SAFETY: the page just allocated, ours alone.
                        unsafe { libc::munmap((AT + LEN - PAGE) as *mut libc::c_void, PAGE) };
                        false
                    }
                    _ => false,
                },
                // (the loader's guard segment)
                KERN_NO_SPACE => smc::host_region(AT as u64).is_some_and(|(start, end, _, max)| {
                    start <= AT as u64 && end >= (AT + LEN) as u64 && max == 0
                }),
                _ => false,
            }
        };
        // SAFETY: a hint, not MAP_FIXED, so no existing mapping is replaced; a mapping placed
        // elsewhere is ours and unmapped at once.
        #[cfg(not(target_os = "macos"))]
        let ok = unsafe {
            let p = libc::mmap(
                AT as *mut libc::c_void,
                LEN,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            if p != libc::MAP_FAILED && p as usize != AT {
                libc::munmap(p, LEN);
            }
            p as usize == AT
        };
        if std::env::var_os("VMMATE_X86_TRACE").is_some() {
            eprintln!("vmmate-x86: addr32 guard at {AT:#x}..{:#x}: {ok}", AT + LEN);
        }
        ok
    })
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub tso: Tso,
    /// Native (ARM64EC) code is entered inline from generated code through its entry thunk
    /// and comes back through `CpuState::resume` (vmmate_x64 sets this; needs
    /// [`Jit::set_ec_bitmap`]).
    pub inline_ec: bool,
    /// With `inline_ec`: `resume` writes the guest return address back to [RSP-8], the slot
    /// ec_call popped it from, before dispatching it. The native callee ran with sp = RSP and
    /// overwrote that slot, so a return to ARM64EC code without an entry thunk (an exit
    /// thunk's continuation reached through an x64 tail jump into ARM64EC code: a C++ unwind
    /// funclet's `jmp operator delete`) failed ec_call's RET check ([RSP-8] == target) and
    /// went back to the run loop, whose table fast path entered ec_call again, for ever
    /// (seen in a launcher's first run, 2026-11-05). Off in a bare Config; the engine
    /// turns it on unless VMMATE_X86_EC_RET_SLOT=0.
    pub ec_ret_slot: bool,
    /// With `inline_ec` (x64 guests): MXCSR's controls follow FPCR across native code (audit
    /// A2). Windows' ARM64EC contract makes MXCSR's controls and FPCR one register,
    /// so an x64 program that calls `_controlfp` or `fesetround` in an ARM64EC CRT has
    /// changed its MXCSR, and a native CRT reads the program's MXCSR out of FPCR.
    /// - Generated code runs under FPCR.FZ16 for MXCSR.DAZ too (Wine's image of DAZ, which
    ///   changes no instruction x86 code can express: only half-precision arithmetic reads
    ///   it, conversions do not), so native code reads DAZ back.
    /// - The stub that takes an inline call's return ([`build_stubs`]: resume) compares
    ///   FPCR's bits 8..24 with what the callee was given ([`crate::state::PENDING_FPCR`]).
    ///   When they differ, RMode, FZ and FZ16 as far as the callee changed them become
    ///   `CpuState::mxcsr`'s RC, FTZ and DAZ ([`crate::interp::mxcsr_with_fpcr_ctl`]), and
    ///   FPCR is made that MXCSR's again, which also drops a trap enable the callee left
    ///   (generated code cannot deliver one: x86-emulator.md 10.15 item 3).
    /// - The engine's ARM64EC CRT does not write FPCR for `_controlfp` or `fesetround`: it
    ///   reaches MXCSR through the accessors xtajit64.dll hooks (pe/xtajit64.c), whose setter
    ///   stores `CpuState::mxcsr` and nothing else. It also stores
    ///   [`crate::state::FPCR_GIVEN_STALE`] as the word, which no FPCR equals, so the
    ///   compare above fires at the return. The fold then takes MXCSR as it stands (FPCR is
    ///   stale) and only rebuilds FPCR from it; [`crate::interp::fpcr_enter`] follows the same
    ///   rule. That costs nothing when nothing changed, and the same rule can carry MXCSR's
    ///   masks later, which FPCR cannot show on a host without trap enables.
    /// - Needs FEAT_FP16 (FPCR.FZ16 is RES0 without it, so the word would never match
    ///   FPCR): the JIT refuses to start without it when this is on.
    /// - Cost, all in stubs: per inline native return MRS FPCR, UBFX, LDR, CMP and a B.NE
    ///   that is not taken; in `fpcr_stub` a TBZ, LSR and STR (and an ORR under FTZ|DAZ); in
    ///   the helper stub two ANDs; out of line, in the fold, 26 instructions at most.
    ///
    /// Off (the default): the stubs are what they were, a native change of FPCR lasts until
    /// generated code is next entered and STMXCSR never shows it. With [`Self::fp_exceptions`]
    /// the compare and the rebuild are built all the same, but MXCSR stands: nothing of FPCR is
    /// folded into it. VMMATE_X86_NATIVE_FPCR=1.
    pub native_fpcr: bool,
    /// Unmasked SSE and x87 exceptions are delivered as #XM and #MF (audit D4;
    /// [`crate::fpx`]). The interpreter raises them: the run loop interprets while
    /// `fpx::interp_now_on` says so, and generated code is left wherever the masks or the x87
    /// error summary can change. With the switch at 1, MXCSR unmasking only invalid,
    /// zero-divide or overflow, and the host keeping their FPCR trap enables ([`hw_enables`]),
    /// generated code runs under those enables instead (`fpx::Mode::Hw`, the hardware path:
    /// [`fpcr_stub`] arms them, x87 zones and native calls (i386's ncall, x64's inline `ec_call`:
    /// MRS, AND, CBZ per call, the resume stub re-arms) run without them, and a trap
    /// re-runs its instruction in the interpreter, fault.rs `try_fp_trap`; a spurious one
    /// only costs time). Off (=0): the generated code is what it was. On with every
    /// exception masked it differs only by design: LDMXCSR and FLDCW test the new word (3
    /// instructions each) and leave when it needs the interpreter; avx.rs `lanes()` changes
    /// the destination only after the point where a float operation can trap (packed MIN and
    /// MAX read vvvv in place, 1 move less; other float forms compute lane 0 into a temporary,
    /// 1 move more); with [`Self::fault_flags`] the float instructions of
    /// [`translate::fp_fault`] read every flag for liveness, so the flags an #XM or #MF context
    /// shows are the guest's even where dead (without it, as at any fault, the live ones); where
    /// the host keeps the enables the stubs grow by 15 instructions (20 with `inline_ret`) and
    /// each x87 zone's entry and end by 1; tests/fp_mode.rs and `hw_stub_tests::hw_stub_cost`
    /// pin these. With [`Self::inline_ec`] (x64) the stub that
    /// takes an inline native call's return compares FPCR with the word [`fpcr_stub`] keeps,
    /// as [`Self::native_fpcr`]'s does: when the callee changed FPCR (a trap
    /// in native code cleared an enable) or set MXCSR through the hooked setter (an ARM64EC
    /// CRT's `_controlfp`), FPCR is rebuilt from MXCSR, which stands, and generated code is left
    /// for the run loop where a class is now unmasked. Per inline native return 5 instructions
    /// (MRS FPCR, UBFX, LDR, CMP, B.NE not taken) and per [`fpcr_stub`] run 2 (LSR, STR); the
    /// rebuild out of line runs only when the compare fires. On by default;
    /// VMMATE_X86_FP_EXCEPTIONS=0 turns it off, =interp uses the interpreter on every host.
    pub fp_exceptions: crate::fpx::Switch,
    /// Upper bound of guest instructions per translated block.
    pub max_block_insts: usize,
    /// RSP-based accesses without an index are thread-private: no ordering for them (FEX's
    /// heuristic). RBP is not exempt: with frame pointers omitted it is a general register that
    /// can point at shared data (`tso_rbp_stays_ordered`, examples/tso_litmus.rs).
    pub tso_stack_exempt: bool,
    /// Reproduce x86 NaN results bit-exactly (default NaN sign, first-operand propagation).
    pub exact_nan: bool,
    /// With `exact_nan`: runs of float operations within a block check for a NaN once, at
    /// their end, and run again with a check per operation when there was one (x86-emulator.md
    /// 10.38; `VMMATE_X86_NAN_DEFER=0` turns it off).
    pub nan_defer: bool,
    /// Direct links to a guest address above the linking block's start enter the target past
    /// its safe-point check; loops still pass one (`Jit::link_entry`, x86-emulator.md 10.38;
    /// `VMMATE_X86_ENTRY_CHECKS=all` turns it off).
    pub back_edge_checks: bool,
    /// Set MXCSR.DE for denormal SSE operands in generated code too (the host FPU has no
    /// such flag without flush-to-zero: an explicit check per float instruction, 4 to 8 extra
    /// instructions per operand; off by default, `VMMATE_X86_EXACT_DE=1`). The other MXCSR
    /// flags come from the host FPSR at no cost; the interpreter always sets DE.
    pub exact_de: bool,
    /// Translated x87 runs under MXCSR.FTZ/DAZ keep FPCR.FZ instead of switching to the
    /// default FPCR (translate.rs `x87_zone`): ~55 ns less per block with x87 code in such a
    /// mode (two MSR FPCR), but x87 denormal operands and tiny results are flushed and x87
    /// status flags of such operations can differ (exec_fuzz: 600 of 100,000 x87/SSE cases with
    /// special values). Off by default (exact); `VMMATE_X86_X87_FZ=fast`.
    pub x87_fz_fast: bool,
    /// An x87 instruction whose fast path follows another's directly keeps the control/status
    /// word, TOP and tags in the registers the previous one left them in instead of loading
    /// them again (three loads, the TOP one store-forwarded on the path to the register
    /// stack's address); the slow paths reload them after the helper. Memory stays current at
    /// every instruction boundary (the epilogues still store). Off by default;
    /// `VMMATE_X86_X87_CARRY=1` (x86-emulator.md 10.43).
    pub x87_carry: bool,
    /// An x87 FADD/FSUB/FMUL/FDIV whose next instruction in the block writes C1 (every x87
    /// load, store, arithmetic, compare, FXCH, FCHS/FABS) leaves C1 alone when its result is
    /// exact, and skips its PE/C1 work when the result is inexact under 24- or 53-bit
    /// precision with SW.PE already set and PE masked: PE is sticky and the next instruction
    /// replaces C1. Not exact in one case: a fault in that next
    /// instruction before it writes C1 (a memory operand that faults) shows the previous C1
    /// unchanged. Off by default; `VMMATE_X86_X87_PE_STICKY=1` (x86-emulator.md 10.44).
    pub x87_pe_sticky: bool,
    /// With `x87_carry`: within a run of adjacent x87 fast paths, the register stack's
    /// doubles are kept in v24..v31 as well (by their slot relative to the run's first TOP), so
    /// a value one instruction stored is the next one's operand without a load. Memory is still
    /// written at every store (faults, helpers and the out-of-line paths read it); the slow
    /// tails reload the copies after the helper. Off by default; `VMMATE_X86_X87_VCACHE=1`
    /// (x86-emulator.md 10.44).
    pub x87_vcache: bool,
    /// With `x87_carry`: runs of adjacent x87 instructions that change only x87 state are
    /// translated twice. A first pass without the per-op special-operand, tiny-result and
    /// overflow screens checks the host FPSR's cumulative IOC/DZC/OFC/UFC once at the run's end
    /// and otherwise rolls back (a snapshot of the stack, TOP, tags, control/status word and
    /// FPSR) to a second pass with today's per-op code. Off by default;
    /// `VMMATE_X86_X87_SCREEN_RUN=1` (x86-emulator.md 10.45).
    pub x87_screen_run: bool,
    /// Runs of adjacent x87 instructions (loads, moves, FXCH, FCHS/FABS, arithmetic, FSQRT,
    /// FCOM, an optional last FST/FSTP m32/m64) get a first pass in plain doubles, inline
    /// before their per-op code: under 24- or 53-bit precision, round-to-nearest and masked
    /// exceptions the doubles are x87's results (the double rounding through binary64 is
    /// innocuous at 24 bits) unless FPSR's IOC/DZC/OFC/UFC say otherwise, checked once at the
    /// run's end; on a flag, a guard that fails (64-bit precision, a kept 80-bit value, ...) or a
    /// page fault the per-op code runs the run instead. Off by default;
    /// `VMMATE_X86_X87_F64=1` (docs/designs/x86-x87-f64.md).
    pub x87_f64: bool,
    /// Reduced precision (FEX_X87REDUCEDPRECISION's model): under 64-bit precision control
    /// (and the reserved 01) x87 FADD/FSUB/FMUL/FDIV/FSQRT results are the doubles, as under
    /// 53-bit precision: no 64-bit rounding out of line, no kept 80-bit result, and the double
    /// runs of [`Config::x87_f64`] admit PC 64 as PC 53. Not exact: opt-in only,
    /// off by default; `VMMATE_X86_X87_REDUCED=1` (docs/designs/x86-x87-fast.md).
    pub x87_reduced: bool,
    /// The double runs of [`Config::x87_f64`] under 64-bit precision control as well, exactly:
    /// every value is the double plus an error bound against x87's 64-bit result (zero for exact
    /// operations); an operation consuming an inexact value needs it exact (checked), a store or
    /// compare certifies its result from the bound, and the values left in registers get their
    /// 64-bit results; anything uncertain rolls back to the per-op code. Off by default;
    /// `VMMATE_X86_X87_PC64=1` (docs/designs/x86-x87-fast.md).
    pub x87_pc64: bool,
    /// FADD/FSUB/FSUBR/FMUL under 64-bit precision with a kept 80-bit operand computed in
    /// line, exactly (the significands' 128-bit product or aligned sum in integer registers,
    /// rounded by RC), instead of the helper; and FDIV/FDIVR/FSQRT under 64-bit precision from
    /// the FMA residual, certified (else the helper). Off by default; `VMMATE_X86_X87_KEPT=1`
    /// (docs/designs/x86-x87-fast.md).
    pub x87_kept: bool,
    /// [`Config::x87_f64`]'s runs without FPSR: an exponent window 2^-L..2^L proved at
    /// translation time (no value of the run can overflow, underflow, divide by zero or be
    /// invalid while the operands it reads lie in it or are zero) is tested on those operands
    /// instead of FPSR's IOC/DZC/OFC/UFC at the entry and the end; with SW.PE already set the
    /// 53-bit variant reads FPSR nowhere. Exact. Acts only with `x87_f64`. The engine turns it on unless
    /// `VMMATE_X86_X87_RANGE=0` (docs/designs/x86-x87-fast.md).
    pub x87_range: bool,
    /// [`Config::x87_f64`]'s runs widened (docs/designs/x86-x87-static.md, step 1): a store ends
    /// no run, so runs hold stores anywhere and move-only runs (a store and three instructions)
    /// are kept; after its first store a run holds moves and stores only. Each store is done in
    /// place after an FPSR check when something since the last could have raised; a failure
    /// after a store deoptimizes forward into the failing instruction's per-op code with the
    /// state the pass has before it (host faults through forward rows of the run table).
    /// Exact. Acts only with `x87_f64`. Off in Config::default() (the crate tests' baseline); the
    /// engine turns it on unless `VMMATE_X86_X87_STATIC=0`.
    pub x87_static: bool,
    /// With `x87_static` (step 2, S1): arithmetic after a run's first store. Every failure after
    /// a store deoptimizes forward to the instruction after the last store, with the state the
    /// pass had after that store, which the pass keeps in registers (a value a later write would
    /// overwrite moves to a register of a free slot, else spills to the ST array). The engine
    /// turns it on with `x87_static` unless `VMMATE_X86_X87_STATIC` is `0` or `1`.
    pub x87_static_arith: bool,
    /// Diagnostic (`VMMATE_X86_X87_SPLITS=1`): every block counts its
    /// entries and its x87 groups' starts by MXCSR controls and SW.PE, and records what ends
    /// each group (translate/x87splits.rs, [`x87_splits_report`]). The translation cache is off.
    /// Costly (+60 % main-thread cycles per frame in a game): never in a timing or perf run.
    pub x87_splits: bool,
    /// With `x87_static`: runs of three or more x87 instructions of any run forms, and of two
    /// that FNSTSW reads right after, even without arithmetic or a store (pops in a
    /// row, and a load, a compare and a status read). The engine turns it on with `x87_static` unless
    /// `VMMATE_X86_X87_SHORT=0`, so `VMMATE_X86_X87_STATIC=1` is step 1 with short runs; step 1
    /// alone also takes `VMMATE_X86_X87_SHORT=0`.
    pub x87_short: bool,
    /// With `x87_static_arith`: runs also hold integer instructions between their x87
    /// instructions (MOV, LEA, ALU and IMUL on registers, plain loads and stores, PUSH and POP;
    /// translate/x87f64.rs `g1_int`), each a commit with a forward state after it (for
    /// argument setup and address arithmetic between x87 instructions). A gap whose code would
    /// call, leave or write the pass's registers, or whose translation state the per-op code does
    /// not reach again, sends the block again without it (`X87_G1_RETRIES`). The engine turns it
    /// on with `x87_static_arith` (`VMMATE_X86_X87_STATIC` unset or =2) unless
    /// `VMMATE_X86_X87_G1=0`.
    pub x87_g1: bool,
    /// With `x87_g1`: runs also hold FNSTSW AX/m16 (the status word stored
    /// with the run's TOP inserted) and Jccs that leave the block through a link slot while it
    /// goes on after them (`nzcv_into_jcc`, a region's side exit): taken, a cold stub writes the
    /// x87 state the pass has there, closes the x87 zone as the per-op code does before the Jcc
    /// and takes the slot; the fall-through stays in registers. A block whose such run does not
    /// hold goes again without it (`X87_NEON_RETRIES`). The engine turns it on with `x87_g1`
    /// unless `VMMATE_X86_X87_NEON=0`.
    pub x87_neon: bool,
    /// With `x87_neon`: its Jccs (a region's side exits; outside regions a block goes on after a
    /// Jcc only into another Jcc). Off in the engine unless `VMMATE_X86_X87_NEON_JCC=1`: no
    /// region forms in macOS's crate-test window, so the half is untested there.
    pub x87_neon_jcc: bool,
    /// With `x87_neon` and `x87_range`: a run whose every variant is
    /// range-certified, met while the x87 zone is closed, runs its certified pass under the
    /// guest's FPCR (FZ changes no value or flag of a certified variant): an entry check of
    /// MXCSR (RC nearest, no trap enable the pass could reach) replaces the zone's open, and
    /// only the run's per-op code and the stubs that enter it open the zone (closed again at the
    /// run's join). Requires FPCR.AH = 0 ([`fpcr_stub`]). The engine turns it on with
    /// `x87_neon` unless `VMMATE_X86_X87_NEON_ZONE=0` (docs/designs/x86-x87-static.md "NEON
    /// part E").
    pub x87_neon_zone: bool,
    /// With `x87_neon`: FCOMI/FCOMIP/FUCOMI/FUCOMIP leave their flags known
    /// (materialized) and in host NZCV as an FCMP of their operands, so the Jcc, SETcc or CMOVcc
    /// after them reads CF, CF|ZF and PF as one B.cond (ZF alone from RFLAGS) instead of the
    /// condition helper, and they join x87 runs (followed only by FXCH and FST/FSTP ST(i)). The
    /// engine turns it on with `x87_neon` unless `VMMATE_X86_X87_NEON_FCOMI=0`
    /// (docs/designs/x86-x87-static.md "NEON part D1").
    pub x87_neon_fcomi: bool,
    /// x87 per-op forms whose fast path computes nothing (FLD/FST/FSTP m64, FLD ST(i),
    /// FST/FSTP ST(i), FXCH, outside planned runs) open no x87 zone: met while the zone is closed
    /// they run under the guest's FPCR, their NaN screens as integer tests (an FCMP there would
    /// trap under FPCR.IDE or IOE and raise the host's IOC); their out-of-line paths are integer
    /// code and helper_fp calls, which run under the default FPCR. Saves the zone's MXCSR test
    /// (about 1.3 ns per x87/SSE crossing pair at the default MXCSR) and its two MSR FPCR under
    /// FTZ/DAZ (about 40 ns per pair, M2). The engine turns it on unless
    /// `VMMATE_X86_X87_FPCRFREE=0`.
    pub x87_fpcr_free: bool,
    /// An x87 FADD/FSUB/FMUL/FDIV fast path outside runs tests its result once,
    /// before the error-free transform: its exponent field within 2^-900 <= |r| < 2^1023
    /// (FMUL; FDIV after its zero-dividend test) or below 2^1023 (FADD/FSUB), else out of line as
    /// before. The window keeps every later rounding (24-bit precision, directed RC) finite, so
    /// the overflow test after rounding goes; FMUL's tiny-product test and constant go too.
    /// The engine turns it on unless `VMMATE_X86_X87_WINDOW=0`.
    pub x87_window: bool,
    /// Tests: every x87 run pass that reaches its join (the guard passed, no rollback, forward
    /// deoptimization or side exit) bumps [`X87_F64_JOINS`] (its address an immediate: the host
    /// slots are full), in release builds as in debug ones. Never saved by the persistent cache.
    /// Off in the engine.
    pub x87_count_joins: bool,
    /// With `Tso::Rcpc`: SSE memory accesses as plain vector loads/stores with a trailing
    /// DMB ISHLD (loads) / leading DMB ISHST (stores) instead of pairs of LDAPUR/STLUR through
    /// general registers. Together with the RCpc scalar accesses this still gives TSO
    /// (load->load and load->store by the acquire side, store->store by ISHST or release).
    pub vec_fence: bool,
    /// With `Tso::Rcpc`: SSE memory accesses plain (no ordering of their own). Data moved
    /// through SSE is still ordered against scalar synchronization: a scalar STLUR (release)
    /// publishes every earlier store, a scalar LDAPUR (acquire) keeps later loads after it, and
    /// LOCK/XCHG are full barriers. Only synchronization *through* vector accesses (an SSE
    /// flag) loses TSO. FEX-Emu makes the same trade-off by default.
    pub vec_plain: bool,
    /// Chain direct branches between blocks.
    pub link: bool,
    /// Continue a block through unconditional direct jumps.
    pub thread_jumps: bool,
    /// Guest code is 32-bit protected mode (i386 WoW64 process).
    pub bits32: bool,
    /// Debugging: every block records its guest address in a per-thread ring ([`block_trace`]).
    pub trace_blocks: bool,
    /// Debugging: run every non-branch instruction through the interpreter (bisects JIT vs.
    /// interpreter/decoder bugs; generated code keeps only the control flow).
    pub interp_only: bool,
    /// Coverage: every block adds its instruction count to [`coverage::EXECUTED`] at entry
    /// (one atomic add per block; `VMMATE_X86_COUNT_INSNS=1`).
    pub count_insns: bool,
    /// i386: a call to a bound native entry runs its native code at the call site
    /// (`Tr::direct_call`; `VMMATE_X86_NDLL_DIRECT=0` turns it off).
    pub direct_native: bool,
    /// The translation of a block goes on after a direct native call (its native return
    /// falls through instead of linking to a block at the return address).
    pub direct_continue: bool,
    /// i386: the flag liveness look-ahead follows a direct CALL into its target (a call does
    /// not change the flags, so the flags live at the call are those live at the target's
    /// entry), as a block ending in that call already does, instead of keeping every flag live
    /// there. Exact. Off by default; `VMMATE_X86_FLAGS_CALLS=1` (x86-emulator.md 10.47). With
    /// [`Config::x64_flags_calls`] it applies to x64 code too.
    pub flags_through_calls: bool,
    /// x64: the flags stay live across CALL and RET as in i386 code (a direct call keeps what
    /// its target reads, an indirect call and a return keep every arithmetic flag), instead of
    /// the Windows x64 ABI rule that takes them as dead there. Hand-written assembly passes
    /// results in flags: mORMot 2's reference-count helper (github.com/synopse/mORMot2, Arnaud
    /// Bouchez; MPL/GPL/LGPL) `lock dec dword [rcx]; setbe al; ret` reads the CF its caller left.
    /// On by default; `VMMATE_X86_X64_FLAGS_CALLS=0` restores the ABI rule (x86-emulator.md 10.47).
    pub x64_flags_calls: bool,
    /// x64: an indirect call through an import slot (`call [rip+disp]` or `[abs]`) that holds
    /// ntdll's ARM64EC RtlAllocateHeap or RtlFreeHeap first tries vmmate-heap's leaf for it
    /// (docs/designs/x64-heap-binding.md): a hit is the call's whole effect, a miss the ordinary
    /// call. Needs the host's [`native::X64_HEAP`] and an enabled descriptor; with `inline_ec`
    /// only. On by default; `VMMATE_X86_X64_HEAP=0` is the kill switch.
    pub x64_heap: bool,
    /// The flags a guest exception's context shows are the guest's at the faulting instruction
    /// (audit F3). Flag liveness otherwise ignores faults: a producer whose flags no later
    /// instruction reads writes no flag record, and a fault before the next producer reports an
    /// earlier instruction's EFLAGS. With this, every instruction that can fault
    /// ([`translate::may_fault`]) counts as a reader of every flag, in a block and in the
    /// look-ahead into its successors; REP CMPS and REP SCAS write their flag record in each
    /// iteration instead of after the loop; BT, BTS, BTR and BTC on memory keep the incoming
    /// flags whole until the operand is read. A loop counter or compare before a block-ending
    /// Jcc whose taken path reads no flag writes its record on the fall-through exit only
    /// (`translate::Tr::exit_record`). Tier 2 is off under it (its regions keep a liveness of
    /// their own), and x64 flags cross calls and returns ([`Self::x64_flags_calls`]: the code
    /// after a RET may fault before it writes a flag); [`Self::call_cont`] (a CALL reads every
    /// flag), [`Self::nzcv_into_jcc`] and [`Self::cf_into_incdec`] stay on, their elisions
    /// bounded by this liveness. Off in `Config::default` (the crate's tests set it); on in
    /// the engine (vmmate-xtajit), `VMMATE_X86_FAULT_FLAGS=0` turns it off.
    pub fault_flags: bool,
    /// A locked operation whose operand crosses a 16-byte boundary (no host atomic covers it)
    /// stops every other thread inside `Emulator::run` for its read and write
    /// (`mem::stop_world`), so an aligned locked operation of another emulated thread on the
    /// overlapping bytes is never lost (audit B5). Generated code does not change (such
    /// operands already run in the interpreter helper); the run loops park at instruction
    /// boundaries; under it the stubs that return from inline native calls order their
    /// in-emulator flag before the next block entry (one DMB, or the stopper's barrier with
    /// [`Config::split_asym`]). Threads in native code count as stopped; native ARM64EC code
    /// itself is not stopped. Process-wide. On by default; `VMMATE_X86_SPLIT_LOCK_EXACT=0`
    /// turns it off.
    pub split_lock_exact: bool,
    /// Under [`Config::split_lock_exact`] the stubs that return from inline native calls (the
    /// resume stub, ec_call's and the inline RET's late paths) leave out their DMB: a stopper
    /// that read a thread's in-emulator byte clear makes that thread run a barrier and reads
    /// the byte again (`mem::set_split_asym`: thread_get_register_pointer_values on macOS,
    /// membarrier on Linux), so the store-load order costs the rare stop instead of every return
    /// from ARM64EC code. Process-wide; no effect where the host has no such
    /// barrier. Off in `Config::default` and in the engine unless `VMMATE_X86_SPLIT_ASYM=1`:
    /// each stop pays about 1.3 us per thread in native code on an M2 (64 blocked threads: a
    /// stop 40x slower) for under 1 ns per return (tests/split_asym_bench.rs).
    pub split_asym: bool,
    /// The translation of a block goes on after a guest CALL (direct or indirect): the
    /// callee's predicted RET returns into the code after the call in the same block instead
    /// of into a link to the block at the return address (one branch less per call, and the
    /// code after the call stays in the caller's block). Dropping the block turns each
    /// continuation's first word (a NOP) into a branch to a dispatch exit, so a RET any thread
    /// still predicts never runs a dropped block's code. Off in a bare Config; the engine turns it
    /// on unless `VMMATE_X86_CALL_CONT=0` (x86-emulator.md 10.47), and the persistent cache
    /// saves such blocks with their continuations.
    pub call_cont: bool,
    /// A CALL to the next instruction (`call $+5; pop reg`, the i386 idiom for the code's own
    /// address) is a push: no return-ring entry and no host BL, which nothing would pop and
    /// which would leave the ring (and the CPU's return stack) one entry off for every return
    /// above it, and the block goes on. Exact. Off by default; `VMMATE_X86_CALL_NEXT=1`
    /// (x86-emulator.md 10.47).
    pub call_next: bool,
    /// A flag producer followed by INC/DEC of a register (`add $4,%esp; dec %ecx`) leaves
    /// its flags in NZCV alone: the INC/DEC overwrites every lazy-flags register and saves the
    /// CF it keeps from NZCV, so the producer's lazy-flags store (four moves) was dead. Exact.
    /// Off by default; `VMMATE_X86_CF_INCDEC=1` (x86-emulator.md 10.47).
    pub cf_into_incdec: bool,
    /// A block that loops to its own entry keeps its YMM upper-half copies (translate/avx.rs
    /// YCache) across the back edge: a preamble after the entry check loads the upper halves
    /// an iteration reads before it writes them into pool registers, the back edge moves (or
    /// loads) each into its register and branches to a loop head after the preamble (with its
    /// own suspend check) instead of to the entry, so no iteration loads an upper half the one
    /// before left in a register; and the copies survive more integer forms (CMOVcc, SETcc,
    /// PUSH, POP, BT, rotates, bit scans). The block is translated once more to learn the
    /// copies (up to three more times while the back edge holds them elsewhere). Exact: the
    /// copies are write-through, the state stays exact at every boundary. Off by default;
    /// `VMMATE_X86_YCACHE_LOOP=1` (lever (d) of x86-emulator.md 10.47).
    pub ycache_loop: bool,
    /// Blocks translated from a host page the smc table gave up on (`smc::given_up`: writes
    /// there no longer fault, so nothing drops their translations when the code changes) compare
    /// their guest bytes with the bytes they were translated from at every entry and leave for
    /// a fresh translation when they differ (XS1: HotSpot keeps nmethod headers next to code,
    /// and a code heap page given up ran patched and reused code from its old translations).
    /// Such a block also ends after every instruction that can write memory
    /// (`interp::may_store`): a store into the block's own bytes does not fault there, and
    /// what follows it then starts a block, translated after the store or entered through
    /// the check; SIG2's entry-checked blocks of untracked pages end there too, with this
    /// switch only. Off by default; `VMMATE_X86_GIVENUP_CHECK=1`.
    pub given_up_checks: bool,
    /// With [`Self::given_up_checks`]: every block checks its bytes at entry, whatever its page's
    /// state, and the first [`STALE_LOG`] blocks found changed are logged with what the smc
    /// table and the host say about their page ([`smc::audit`]). A diagnostic for code that
    /// changed without a fault (Signal's V8 lazy-compiled the same WebAssembly function
    /// for ever, its jump-table slot run stale); about 5 times slower in hot loops. Off by
    /// default; `VMMATE_X86_GIVENUP_CHECK=all`.
    pub check_every_block: bool,
    /// With [`Self::check_every_block`]: ntdll's x64 system-call stubs are still translated as
    /// direct ARM64EC calls (unchecked), as without the switch, instead of running their
    /// `syscall` through Wine. A diagnostic that splits the every-block check's two effects
    /// (the check's timing against the stubs' return path through the run loop). Off
    /// by default; `VMMATE_X86_GIVENUP_CHECK_INLINE=1`.
    pub check_keeps_inline_stubs: bool,
    /// Keep every published tier-1 block's guest bytes for the stale scan ([`stalescan`],
    /// started by the host with `VMMATE_X86_STALE_SCAN=<ms>`; diagnostic). Off by default.
    pub stale_scan: bool,
    /// The translation lock ([`SharedJit::lock`]) on Apple hosts: 0 (default) a pthread mutex
    /// (std's), whose contended unlock is a system call (`__psynch_mutexdrop`: 4 % of a game's
    /// main-thread samples); N > 0 an `os_unfair_lock` taken after up to N spins
    /// while it is held (2-3x the lock throughput of std's at 4-6 threads in a host
    /// microbench, with 5-20x fewer context switches). Elsewhere always std's.
    /// Off until an engine A/B: `VMMATE_X86_UNFAIR=1` makes xtajit set 128,
    /// `VMMATE_X86_LOCK_SPIN=<n>` tunes it.
    pub lock_spin: u32,
    /// Every block spins this many iterations at entry (a register-only loop: no memory access,
    /// no barrier, flags untouched): a pure slowdown for timing experiments (a
    /// diagnostic; the persistent cache is off with it). 0 (default): none;
    /// `VMMATE_X86_BLOCK_SPIN=<n>`.
    pub block_spin: u32,
    /// SPIN-THREADS (jit/spinwait.rs): a poll loop (a back edge to a translation's
    /// own entry whose body only reads memory and carries no induction variable: a guest
    /// busy-wait) calls [`spinwait::helper_spinwait`] at each entry, which lets a wait spin
    /// its first 50 us and then sleeps per iteration, so the core goes to the threads waited
    /// for. Off in `Config::default()`: generated code is word for word what it was without
    /// it. xtajit turns it on with `VMMATE_X86_SPINWAIT=1`.
    pub spinwait: bool,
    /// TSC-PAUSE (FEX's SmallTSCScale): RDTSC's left shift in translated code
    /// (0: the raw counter; 6 scales the 24 MHz counter to 1.536 GHz). It must equal
    /// [`crate::cpuid::tsc_shift`], the interpreter's and CPUID leaf 0x15's: xtajit sets both
    /// from one `crate::cpuid::set_tsc_scale` (`VMMATE_X86_TSC_SCALE=1`). Part of the codegen
    /// key. 0 in `Config::default()`.
    pub tsc_shift: u8,
    /// TSC-PAUSE: PAUSE is an ISB (the back-off of Rust's `spin_loop` on AArch64) instead of
    /// nothing. Tier 2 does not lower PAUSE, so a loop with one stays in tier 1. Off in
    /// `Config::default()`; xtajit turns it on with SPIN-PARK (Skylake's PAUSE is about
    /// 140 cycles, an Apple ISB about 10 ns, nothing about 0, so PAUSE-counted spins of CS/SRW and
    /// job systems end about 3x sooner than on Windows instead of 20-40x) unless
    /// `VMMATE_X86_PAUSE_ISB` is set (=1 on, any other value off).
    pub pause_isb: bool,
    /// PREFETCHh / PREFETCHW (Op::Nop with a memory operand) are one PRFUM (NTA: PLDL1STRM,
    /// T0: PLDL1KEEP, T1: PLDL2KEEP, T2: PLDL3KEEP, W: PSTL1KEEP) instead of nothing.
    /// Tier 2 still drops them. Off in `Config::default()`;
    /// `VMMATE_X86_PREFETCH=1`.
    pub prefetch: bool,
    /// LFENCE and SFENCE emit no barrier under TSO (DMB ISHLD / ISHST without it), and an
    /// LFENCE or MFENCE before a branch or at a block's end is DSB ISH; ISB.
    /// On in `Config::default()`; `VMMATE_X86_FENCE_LITE=0`: every fence a DMB ISH as before.
    pub fence_lite: bool,
    /// RDTSC at a block's start (or a call continuation's) is one plain MRS CNTVCT_EL0, as
    /// x86's unordered RDTSC, instead of the ordered read kept for a fence that ended the block
    /// before. Needs `fence_lite` (whose block-end
    /// fences order it). Off in `Config::default()`; the engine turns it on unless
    /// `VMMATE_X86_RDTSC_PLAIN=0` (faithful.c tsc.* passed with it: XLSMALL2-FAITHFUL).
    pub rdtsc_plain: bool,
    /// LOCK BTS/BTR/BTC, NEG and NOT on memory inline as LSE atomics, and a locked operand
    /// misaligned inside one 16-byte granule as its LSE atomic (FEAT_LSE2) instead of the
    /// interpreter helper. On in `Config::default()`;
    /// `VMMATE_X86_LOCK_INLINE=0`: the helper as before.
    pub lock_inline: bool,
    /// With `lock_inline`: a 2/4/8-byte locked operand (not LOCK NEG, which
    /// reads first) runs its LSE atomic with no 16-byte granule test in front. One across a
    /// granule takes the LSE alignment fault, which `fault::try_lock_split` turns into the
    /// split-lock helper path after the fast path (`B.NV` over it, then a marker naming a
    /// dead scratch register), and the site is back-patched to a stub that tests first, so a
    /// split site faults once. On in `Config::default()`; `VMMATE_X86_LOCK_FAULTSPLIT=0`:
    /// the 3-word test before every such atomic, as before.
    pub lock_faultsplit: bool,
    /// FEAT_AFP (M4 and later): generated code runs under FPCR.AH (x86's NaN,
    /// default-NaN and MIN/MAX rules, flushing after rounding), FIZ = MXCSR.DAZ, FZ = MXCSR.FTZ
    /// and NEP (a scalar operation keeps the destination's other lanes), so DAZ alone and FTZ
    /// alone run in generated code, and scalar SSE arithmetic writes its destination directly
    /// (no temporary and INS, no NaN screen). Every way into native code (ncall, the EC thunk
    /// and return paths, helpers, x87 zones) clears AH/FIZ/NEP. xtajit sets it only where
    /// vmmate-hostcaps reports FEAT_AFP and VMMATE_X86_AFP=1, never with `native_fpcr`.
    /// Unverified on hardware (no M4 here). Off in `Config::default()`.
    pub afp: bool,
    /// The translation of a block goes on after a Jcc whose fall-through is another Jcc (`cmp;
    /// je; jl`, compare trees): the next Jcc reads the flags from host NZCV in the same block
    /// instead of from the lazy flags at the entry of a linked block, and the producer's
    /// lazy-flags store goes when no exit of the chain reads them. Each Jcc of the chain leaves
    /// through its own link slot when taken. Exact. Off by default; `VMMATE_X86_NZCV_JCC=1`
    /// (x86-emulator.md 10.47).
    pub nzcv_into_jcc: bool,
    /// An x87 zone open at a block's last instruction, a direct JMP or Jcc, stays open across
    /// the branch: each exit closes it on its own path behind an express word, which a link
    /// patches into a branch past the zone switch of a target whose first instruction opens a
    /// zone (back edges through a stub that keeps the safe-point check), so a loop of x87
    /// blocks switches FPCR (and loads MXCSR) once instead of twice per crossing. Exact. Off by
    /// default; `VMMATE_X86_X87_ZONE_LINKS=1` (x86-emulator.md 10.47).
    pub x87_zone_links: bool,
    /// Forms that took the interpreter helper translated natively (XC1 lever (c)): VCVTPS2DQ
    /// x/ymm under a nearest MXCSR.RC (a directed one re-runs it in the interpreter), DPPS,
    /// DPPD and VDPPS x/ymm, and the SSSE3 PHADDW/D/SW, PHSUBW/D/SW, PABSB/W/D and PMULHRSW
    /// with their VEX forms. Exact. Off by default; `VMMATE_X86_NATIVE_FORMS=1`
    /// (x86-emulator.md 10.47).
    pub native_forms: bool,
    /// MASKMOVDQU translated natively instead of through the interpreter helper: the selected
    /// bytes only (one STR Q when all 16 are), within one 4 KB page; a destination that
    /// crosses a page or has a segment override takes the helper. Faults and the bytes other
    /// threads see are the helper's. A desktop app's image code can run millions of them per
    /// launch. On in the engine (vmmate-xtajit) unless `VMMATE_X86_MASKMOV=0`; off in
    /// `Config::default()`, the tests' helper baseline; lever `maskmov` (x86-emulator.md 10.54,
    /// 10.55).
    pub maskmov_inline: bool,
    /// Monomorphic inline caches for indirect CALLs (FF /2): the site compares the target with
    /// the guest address its literal holds and on a match calls that target's translation with
    /// a BL (a link slot), else its own table probe as without the cache; the first target the
    /// probe finds translated fills the literal (jit/ic.rs). Exact. Off by default;
    /// `VMMATE_X86_IC=1` or `calls` (x86-emulator.md 10.48).
    pub ic_calls: bool,
    /// ... for indirect JMPs (FF /4), with a B; `VMMATE_X86_IC=1` or `jumps`.
    pub ic_jumps: bool,
    /// Statistics: every inline table probe, indirect-stub entry and inline-cache hit adds one
    /// to its counter ([`ic::PROBES`], [`ic::STUB_PROBES`], [`ic::HITS`]; one atomic add each;
    /// `VMMATE_X86_COUNT_IND=1`), and so does every tier-1 return-ring push and pop
    /// ([`ic::RING_PUSHES`], [`ic::RING_POPS`]). Never saved by the persistent cache.
    pub count_ind: bool,
    /// A single-step block (the trap flag; set by the run loop only): its one instruction
    /// leaves to the dispatcher whatever it does: indirect branches and returns are plain
    /// dispatch exits (no table probe, no predicted-return ring), calls push no ring entry,
    /// slots request no link, no branch back to the block's own entry, no native entry.
    pub single_step: bool,
    /// Tier 2 (block XO1 prototype, docs/designs/x86-opt-tier.md): a loop head whose back
    /// edge is linked is profiled for this many iterations and compiled as a region
    /// ([`tier2`]). 0, the default: off (`VMMATE_X86_TIER2=1`: 32, or
    /// `VMMATE_X86_TIER2_ITERS`).
    pub tier2: u32,
    /// Tier 2's heat (Octane): a loop head is profiled at the this-many-th exit
    /// through an unlinked back-edge slot to it (each before that one more dispatch). 1, the
    /// default: at the first; the engine's is `VMMATE_X86_TIER2_HEAT`, 8 unless set.
    pub tier2_heat: u32,
    /// Tier 2's loop span (Octane): a back edge asks for its head only when the block
    /// it leaves starts at most this many bytes after the head, and never a call's slot (0, the
    /// default: any slot; the
    /// engine's is `VMMATE_X86_TIER2_SPAN`, 4096 unless set).
    pub tier2_span: u64,
    /// Tier 2's profile budget (Octane), per mille of the wall time since the first
    /// head asked (after 100 ms of grace): past it, heads stay in tier 1 unprofiled. 0, the
    /// default: none; the engine's is `VMMATE_X86_TIER2_BUDGET`, 10 (1 %) unless set.
    pub tier2_budget: u32,
    /// Tier 2 for 32-bit code (i386 guests, XPERF-T2I386, docs/designs/x86-t2-i386.md): with
    /// [`Config::tier2`] on, a 32-bit translator's loops tier up too. Off by default
    /// (`VMMATE_X86_TIER2_I386=1`); off, 32-bit code is translated exactly as without it.
    pub tier2_i386: bool,
    /// Boundary counters (BC1, `VMMATE_BOUNDARY_STATS=1`): the offset from the guest state
    /// pointer (x28) of a per-thread pointer to a u64 that the `ec_call` stub adds 1 to on every
    /// inline x64 -> ARM64EC call; 0 (default): nothing emitted.
    pub ec_count_off: u32,
    /// JIT-heavy guests (V8, .NET; XPERF-JITAPP, docs/designs/x86-jitapp.md): a block dropped
    /// by a write fault to its page is parked with its host code and revived at its next miss
    /// when the guest bytes it depends on are unchanged (checked after its pages are
    /// write-protected again), instead of being translated again; a drop unindexes its blocks
    /// in one pass. Changes no generated code. Off by default; `VMMATE_X86_JITAPP=1`.
    pub jitapp: bool,
    /// OCTANE-JIT 1.1 (docs/designs/x86-smc-hold.md): a drop of translations whose
    /// guest range lies outside the bytes live_in's memos were computed from (rounded out to
    /// host pages: smc tracks a whole page) keeps the memos; before, every drop cleared them,
    /// in a write fault under every owner's translator lock. Changes no generated code. Off by
    /// default; the engine turns it on unless `VMMATE_X86_SMC_TRIM=0`.
    pub smc_trim: bool,
    /// OCTANE-JIT 1.2 (docs/designs/x86-smc-hold.md): under [`Self::jitapp`], parked
    /// blocks are indexed by host page, and an invalidation other than a write fault's forgets
    /// only those with a page in its range (before: every parked block once the range met their
    /// span). Changes no generated code. Off by default; the engine turns it on unless
    /// `VMMATE_X86_PARK_RANGE=0`.
    pub park_range: bool,
    /// XPERF-DISPATCH (docs/designs/x86-dispatch2.md): cheaper edges between blocks. The return
    /// ring is pushed with one STP (pre-index) and an ORR and popped with one LDP (post-index),
    /// with no wrap masking (the ring's layout wraps a push by one bit, and the indirect stub
    /// clamps the one pop past its top); CALL pushes and RET pops the guest return address
    /// with one writeback STR/LDR; ZF/SF of a known ADC/SBB are computed inline instead of in
    /// the flags helper. Off by default; `VMMATE_X86_DISPATCH2=1`.
    pub dispatch2: bool,
    /// Tier-1 local regions (XPERF-REGION, docs/designs/x86-region-tier1.md): the translation
    /// goes on after a conditional branch, whose taken target becomes a back edge to the
    /// entry, an out-of-line path of the same translation (a forward target near the entry,
    /// translated from a copy of the translator state at the branch), or a linked side exit, up
    /// to this many guest instructions over all paths. Flags stay in NZCV and in the static
    /// lazy-flag kind along each path; liveness runs over the region. Never saved by the
    /// persistent cache. Only in mapped PE images ([`Jit::in_image`]). 0, Config's default: off;
    /// the engine (xtajit) sets 256 unless `VMMATE_X86_REGION=0` (`=1,<n>`: n).
    pub region_max: usize,
    /// XPERF-AVX: media-kernel SIMD codegen levers, a set of [`AVXQ_FORMS`],
    /// [`AVXQ_LANES`] and [`AVXQ_DEFER`] bits. Exact. 0 in `Config::default()` (the tests'
    /// baseline): none, and generated code is word for word what it was without them. The
    /// engine (vmmate-xtajit) runs every lever unless `VMMATE_X86_AVXQ=0` ([`avxq_from`]).
    pub avxq: u8,
    /// XPERF-D2PLACE (docs/designs/x86-align.md): where translations land in the code cache.
    /// [`CodeAlign::Loops`] starts a 64-byte window at each loop head (a block's back-edge
    /// target, or the entry of a block that is a backward branch's target), so a hot loop's
    /// layout no longer depends on the sizes of the blocks placed before it;
    /// [`CodeAlign::All`] does that for every block. No generated word changes but those that
    /// depend on where the block is. Off in `Config::default`; xtajit's default is Loops
    /// (`VMMATE_X86_ALIGN`, [`align_switch`]).
    pub align: CodeAlign,
    /// XPERF-MMXLAZY: a translated MMX write stores the 64-bit value only (and, once
    /// per run, the sign/exponent and `X87::st_stale`), not the register's x87 double; readers of
    /// the doubles recompute stale ones first (crate::x87 "MMX aliasing", [`crate::x87::mmx_sync`];
    /// the x87 translator's prologue checks). Exact. Off (default): generated code is word for
    /// word what it was without it. The engine turns it on unless `VMMATE_X86_MMXLAZY=0`.
    pub mmx_lazy: bool,
    /// XPERF-FLAGINL (ALGO 1-flags.md F1/F2): flag work inline instead of a helper.
    /// TZCNT/LZCNT define the flags Intel leaves undefined (SF/OF/AF/PF: FEX's rule, OF = AF = 0,
    /// SF and PF of the result) and BSF/BSR leave a TEST of the source's (ZF exact, the others
    /// defined), instead of materializing the previous producer's; SHRD with OF read builds its
    /// RFLAGS inline (the interpreter's values) instead of running in the interpreter; a full
    /// materialization of a 32/64-bit ADD/SUB/LOGIC/INC/DEC record is inline; a condition after
    /// an unknown INC/DEC/ADD and the CF INC/DEC keep after an unknown shift or ADC/SBB are
    /// evaluated inline. Off (default): generated code is word for word what it was without it.
    /// The engine turns it on unless `VMMATE_X86_FLAGINL=0`.
    pub flag_inline: bool,
    /// XLAT-2X PUSHIDX (push/pop are a large share of i386
    /// instructions, 0.41 host instructions per guest instruction for the RSP update): PUSH is
    /// one pre-index STR and POP r64 (r32 in 32-bit code) one post-index LDR into the register,
    /// as FEX emits them, instead of a store or load and a separate RSP update. A faulting
    /// access leaves RSP as it was (no writeback on a synchronous abort, as push_return relies
    /// on under `dispatch2`). Off (default): generated code is word for word what it was without
    /// it. The engine turns it on with `VMMATE_X86_PUSHIDX=1`.
    pub push_index: bool,
    /// XPERF-CC128 (ALGO 3-control-flow.md lane A): code caches of 128 MiB (the whole
    /// B/BL reach, patch arena included) instead of 64 MiB, so a large app replaces its cache
    /// (a full retranslation) less often: one game fills 90 % of 64 MiB, Octane replaces it 2-4
    /// times a run. Virtual space only: pages are committed as code is written. Off (default):
    /// 64 MiB. The engine turns it on unless `VMMATE_X86_CC128=0`.
    pub cc128: bool,
    /// XPERF-UNITS (docs/designs/x86-cache-churn.md B): up to this many code caches
    /// (units) stay live, 2 to [`MAX_UNITS`] (0 or 1: off). A full cache becomes an older unit
    /// whose blocks stay linked and in the table, instead of every translation being forgotten;
    /// once all are full, the oldest unit's blocks alone are dropped (FIFO units, Hazelwood &
    /// Smith, CGO 2004). A link between units beyond B/BL reach goes through an `LDR X17; BR
    /// X17` veneer in the linking block's unit. The engine turns it on with
    /// `VMMATE_X86_CACHE_UNITS=<n>`.
    pub cache_units: u8,
    /// XPERF-RECLAIM (docs/designs/x86-cache-churn.md, row 156 G1): a retired
    /// code cache (replaced, or an evicted unit) is unmapped once no thread can still run code
    /// in it, return into it or predict a return into it ([`Jit::reclaim`]); a thread parked
    /// in an inline native call keeps only the cache it returns into. Off, retired caches stay
    /// mapped for the process's life. The engine turns it on unless
    /// `VMMATE_X86_CACHE_RECLAIM=0`.
    pub cache_reclaim: bool,
    /// Bytes of each code cache (tests: small caches that fill and are replaced often); 0
    /// (default): 64 MiB, or 128 MiB with [`Self::cc128`]. Rounded up to 16 KiB, at least 4 MiB (the
    /// patch arena's 1 MiB included).
    pub cache_bytes: usize,
    /// XPERF-XLATECUT: translations reuse the Jit's code buffer and
    /// working vectors ([`translate::Scratch`], publish's runs, pages and merged look-ahead)
    /// instead of allocating them per block, and publish write-protects a block's pages in one
    /// smc section ([`smc::protect_each`]); the engine keeps it on unless
    /// `VMMATE_X86_XLATE_POOL=0`.
    pub xlate_pool: bool,
    /// XPERF-XLATECUT: every Jcc canonical at its start in the first pass, as
    /// the statemap check's eager retranslation makes it (in one game's sample every eager
    /// instruction was a Jcc, in 36 % of blocks); the engine keeps it on unless
    /// `VMMATE_X86_XLATE_JCC=0`.
    pub xlate_jcc: bool,
    /// LOCKFREE-HITS: a block that exists is found without the lock when the indirect
    /// table's slot holds another one, through a second-level index ([`hitindex`]), and an
    /// exit's link to such a block is deferred while the lock is busy (replayed at the thread's
    /// next lock take); the engine keeps it on unless `VMMATE_X86_LOCKFREE_HITS=0`.
    pub lockfree_hits: bool,
    /// XPERF-ADDR32FOLD (ALGO 4-memory-ordering.md lane A; i386 only): `[base+disp]`
    /// and `[base+index*s+disp]` accesses with 0 < disp < 16 KiB keep the displacement in the
    /// access's own offset (LDUR/LDR immediate) instead of adding it first with a W ADD. The
    /// host address then differs from the guest's wrapped one only when the sum passes 4 GB,
    /// where the guest's lands below 16 KiB (the null region, never mapped) and the host's in
    /// [`addr32_guard`]'s inaccessible 64 KiB: both fault, at the same address modulo 4 GB.
    /// Honoured only while that guard is reserved ([`Jit::new`] clears it otherwise, and for
    /// 64-bit code). Off (default): generated code is word for word what it was without it.
    /// The engine turns it on unless `VMMATE_X86_ADDR32FOLD=0` (the loader's
    /// `VMM_A32GUARD` segment holds the guard under Wine).
    pub addr32_fold: bool,
    /// ADDR32CARRY (i386 only, with [`Config::addr32_fold`] and its guard):
    /// the address a plain MOV computed into a register serves the next instruction's access
    /// of the same base, index and scale within -256..=255 of it (`Tr::access_addr`: int64
    /// halves on i386). Off in `Config::default()`; the engine turns it on unless
    /// `VMMATE_X86_ADDR32CARRY=0`. Off: generated code is word for word what it was without.
    pub addr32_carry: bool,
    /// TIER3 STATEMAP (docs/designs/x86-tier3.md): per-instruction state records in tier-1
    /// translations, applied on every raising path (jit/statemap.rs). Off in
    /// `Config::default()`; the engine (xtajit) turns it on unless `VMMATE_X86_STATEMAP=0` or
    /// `VMMATE_X86_FUNC=0`. Without a producer of records (FLAGS2, YWB) generated code is word
    /// for word what it is with it off (`VMMATE_X86_STATEMAP_CHECK`).
    pub statemap: bool,
    /// Test hook of [`Config::statemap`] (never set by xtajit): under `Config::fault_flags`,
    /// every instruction whose lazy record is a known producer's gets a pending record naming
    /// x13's kind and x14/x6/x7, which the fault paths then apply instead of the stored record
    /// (the same values), and which the publish check holds to the construction rule.
    pub statemap_shadow: bool,
    /// TIER3 FLAGS2 (WP-B, docs/designs/x86-flags2.md): under [`Self::fault_flags`], an
    /// ADD/SUB/CMP/AND/OR/XOR/TEST of 32/64-bit registers or an immediate whose flags only a
    /// possible fault reads writes no flag record; its operands stay where it computed them, each
    /// instruction after it records where they are (`translate::flags2`), and the record is
    /// written only where something other than a fault would read the lazy-flag registers.
    /// Ignored without [`Self::statemap`] ([`Self::flags2_on`]). Off in `Config::default`; in the
    /// engine on unless `VMMATE_X86_FLAGS2` is set to anything but 1, STATEMAP is off or `FUNC=0`
    /// (vmmate-xtajit `func_switches`).
    pub flags2: bool,
    /// TIER3 YWB (WP-C): YMM upper halves are write-back. Unstored halves stay in the pool
    /// registers v24..v31 across instructions that can fault, and the instruction's state
    /// record says which register holds each one (translate/avx.rs). Ignored without
    /// [`Self::statemap`] ([`Self::ywb_on`]). Off in `Config::default()` (tests); in the engine
    /// (xtajit `func_switches`, [`func_from`]) on while `VMMATE_X86_YWB` and
    /// `VMMATE_X86_STATEMAP` are unset or 1 and `VMMATE_X86_FUNC` is not 0 (`YWB=0` kills it).
    pub ywb: bool,
    /// TIER3 UNIT: function units of at most this many guest instructions. 0 (default): off;
    /// `VMMATE_X86_UNIT=1` ([`UNIT_CAP_DEFAULT`]) or `=1,<n>` (clamped to 16..=[`UNIT_CAP_MAX`]).
    pub unit_cap: u32,
    /// OPT-X64 B2.1: FLAGS2 pending flag records inside x64 function units
    /// (`VMMATE_X86_UNIT_FLAGS2`, on for x64 unless `=0`; off in `Config::default()` and i386).
    pub unit_flags2: bool,
    /// OPT-X64: back-edge exits a hot-entry unit target waits for before tiering up
    /// (`VMMATE_X86_UNIT_HEAT`, default [`UNIT_HEAT_DEFAULT`] on x64; `0` = immediate as on i386
    /// and in `Config::default()`).
    pub unit_heat: u16,
    /// CALLINL (docs/designs/xlat-2x-plan.md 8): a tier-1 block goes on into the callee of a
    /// direct CALL whose code is a short leaf (straight-line, ending in RET or RET imm16), and
    /// from its RET on at the code after the CALL. The CALL keeps its push and the RET its pop;
    /// the ring entry, the BL, the ring pop and the host RET go, and the RET compares the popped
    /// address with the CALL's return address, leaving through the ring-miss exit when they
    /// differ. Exact. Never in a function unit, a region, a staging translation, a single step
    /// or an entry-checked block; units, funcseed and tier 2 see the original callee. Off in
    /// `Config::default()` (tests); the engine turns it on unless `VMMATE_X86_CALLINL=0`
    /// (i386).
    pub call_inline: bool,
    /// XLAT-LINK T2POLL (docs/designs/x86-xlink.md): tier 2 places each loop's safe-point check where it
    /// is cheapest: on the loop's back edges (the latch, HotSpot's placement) instead of its
    /// header, so a loop entered and left without iterating pays none; none at all for a loop
    /// whose every iteration already passes another check (an inner loop's, or a loop-exit
    /// check); and under `Tso::Hardware` the loop-exit checks without their DMB ISHLD (loads
    /// are ordered already). Off (default): tier 2's code is what it was. The engine turns it on unless `VMMATE_X86_T2POLL=0`.
    pub t2_poll: bool,
    /// XLAT-LINK T2RETFWD (docs/designs/x86-xlink.md): tier 2 keeps what it knows about the return-address
    /// slots of the calls it inlined across joins (loop heads inside a callee), so a RET after a
    /// loop is forwarded instead of guarded, when every edge into the join brings the same slot;
    /// a region where one does not is compiled again without it. Off (default): slots are
    /// forgotten at every join as before. The engine turns it on unless `VMMATE_X86_T2RETFWD=0`.
    pub t2_ret_fwd: bool,
    /// XLAT-LINK CALLLIT (docs/designs/x86-xlink.md): in 32-bit code a CALL's return address (above
    /// 0xffff) comes from a literal at the block's end, one LDR instead of MOVZ + MOVK. Off
    /// (default): generated code is what it was. The engine turns it on unless `VMMATE_X86_CALLLIT=0`.
    pub call_lit: bool,
    /// XLAT-LINK RINGFAULT (docs/designs/x86-xlink.md), with `dispatch2`: a CALL's ring push is
    /// `adr; stp x9, x10, [x24, #-16]!` without the ORR that wraps a push from the ring's
    /// bottom; such a push goes on into the page below the ring, and the one after that page
    /// faults in the guard below it, where the fault handler moves the cursor to the empty top
    /// and runs the push again ([`ring_wrap_fault`]: the entries below are lost, as the oldest
    /// are when the ring wraps). Off (default): generated code is what it was.
    /// The engine turns it on unless `VMMATE_X86_RINGFAULT=0`.
    pub ring_fault: bool,
    /// RING-KEEP: [`JitThread::run`] starts at the return ring's cursor the
    /// last run left (stored at every exit under `call_cont`) instead of the empty ring, when
    /// that cursor lies in this thread's ring and the entry it points at predicts the address
    /// the run starts at: the host ran the RET that entry was pushed for (a WoW64 system call's
    /// BOP, a native call's return), so the run pops it and the returns after it hit. Anything
    /// else (exception dispatch, NtContinue, an APC, a context load, another ring's cursor)
    /// starts at the empty ring as before. Every pop still compares the entry's guest address
    /// with the target, and the ring is emptied at an epoch change before generated code runs,
    /// so a kept entry never leads into other code ([`JitThread::ring_start`]). Off (default):
    /// every run starts at the empty ring. Generated code is the same either way. The engine
    /// turns it on unless `VMMATE_X86_RING_KEEP=0`.
    pub ring_keep: bool,
    /// [`Config::call_inline`]'s callee length cap in guest instructions, RET included
    /// (`VMMATE_X86_CALLINL_MAX`, 1..=[`CALL_INLINE_MAX`]).
    pub call_inline_max: u32,
    /// CALLINL's big leaves: with [`Self::call_inline`], a leaf longer than
    /// [`Self::call_inline_max`] and at most this many guest instructions (RET included) is
    /// inlined too when it lies in a mapped PE image, every host page of it was not writable
    /// when tracked and never written (`smc::read_only_unwritten`), and fewer than
    /// [`INL_COPIES_MAX`] live blocks hold a copy of it. Its budget is its own: the caller's
    /// instructions before the CALL do not shorten it. 0 (`Config::default()`): off; the
    /// engine uses [`CALL_INLINE_BIG`] on x64 and 0 on i386 unless `VMMATE_X86_CALLINL_BIG=<n>`
    /// (0 off, at most [`CALL_INLINE_BIG`]).
    pub call_inline_big: u32,
    /// OPT-X64 CALLINL_TAIL: with [`Self::call_inline`] and
    /// [`Self::call_inline_big`], an inlined big leaf's instructions do not count against the
    /// caller's `max_block_insts` budget, so the caller continues through its post-`Inl::Ret`
    /// epilogue tail into the same block (e.g. a caller that calls a large AVX2 leaf and
    /// finishes with a short reduction epilogue).
    /// Decoding stops before a second `CALL`/`CALLIND` (so at most one big leaf sits in any
    /// block and twin calls both inline cleanly) or a `WIDE_PAGES / 2` span. Off in
    /// `Config::default()`; x64 on unless `VMMATE_X86_CALLINL_TAIL=0`; i386 off.
    pub call_inline_tail: bool,
    /// CALLINL-U (docs/designs/x86-callinl-unit.md): a function unit
    /// ([`Self::unit_cap`]) holds the short leaf callee of each direct CALL its block goes on
    /// after, as [`Self::call_inline`] does for a tier-1 block (the same leaf scan, the same
    /// push, pop and guard): the callee's instructions follow the CALL in the same unit block,
    /// within the unit's cap. Not a callee whose bytes the unit holds (its entry, its blocks, the
    /// call site). Independent of [`Self::call_inline`]. Off in `Config::default()` (tests); the
    /// engine turns it on unless `VMMATE_X86_CALLINL_UNIT=0`.
    pub call_inline_unit: bool,
    /// CALLINL-X87: an inlined leaf (under [`Self::call_inline`] or
    /// [`Self::call_inline_unit`]) may hold x87 instructions, translated by the x87 emitters as
    /// in any block; the x87 zone closes before the inlined CALL and RET (the guard's miss leaves
    /// under the default FPCR) and x87 runs never span them. Off in `Config::default()`; the
    /// engine turns it on unless `VMMATE_X86_CALLINL_X87=0`.
    pub call_inline_x87: bool,
    /// HOT-TIER stage B (docs/designs/x86-t2-func.md): tier 2 seeds at hot function
    /// entries too. A block translated as a direct CALL's target, a known function entry
    /// (jit/funcseed.rs) or a head counted before starts, after its safe point, with a
    /// countdown on its head's counter (the data area's [`data::T2F`]); below zero it asks
    /// tier 2 ([`T2F_ASK`]), which patches the countdown out once the head is installed or
    /// refused. Only with tier 2 on for the code ([`Config::t2_on`]). Off in
    /// `Config::default()`; the engine turns it on unless `VMMATE_X86_T2FUNC=0`.
    pub tier2_func: bool,
    /// [`Self::tier2_func`]'s calls before a head asks (`VMMATE_X86_T2FUNC_HOT`, 4096).
    pub t2func_hot: u32,
    /// [`Self::tier2_func`]'s invocations profiled per head (`VMMATE_X86_T2FUNC_K`, 16).
    pub t2func_k: u32,
    /// [`Self::tier2_func`]'s call-outs with region continuations (only with it on); off in
    /// `Config::default()`, the engine's unless `VMMATE_X86_T2FUNC_CALLOUT=0`.
    pub t2func_callout: bool,
    /// [`Self::t2func_callout`] for indirect CALLs (docs/designs/x86-t2-func.md §10): a
    /// called-out indirect CALL falls through its region's guards into tier 1's indirect CALL
    /// (inline table probe, BLR) with a ring entry for a region continuation, instead of a guard
    /// miss. Off in `Config::default()`; on in the engine unless `VMMATE_X86_T2FUNC_ICALL=0`.
    pub t2func_icall: bool,
    /// A function region's RET out of its frame is tier 1's RET inside the region (pop, ring
    /// compare, RET to the ring's host) instead of an exit to a tier-1 block at the RET (see
    /// docs/designs/x86-t2-func.md §10). Off in `Config::default()`; on in the engine unless
    /// `VMMATE_X86_T2FUNC_RET=0`.
    pub t2func_ret: bool,
    /// SIMDLOWER (docs/designs/xlat-2x-plan.md 9): RCPPS/RCPSS and RSQRTPS/RSQRTSS as FRECPE /
    /// FRSQRTE and one exact Newton step in double, narrowed by integer work, with no FPSR
    /// access (within x86's 1.5 * 2^-12; other bits than the correctly rounded value, which the
    /// interpreter then computes too: [`crate::simdl`]). Off by default; `VMMATE_X86_SIMDLOWER=1`.
    pub simd_lower: bool,
    /// XLAT-2X SHUF1 (in SSE matrix code the SHUFPS that splat a lane were a
    /// third of the host words, 5 words each): tier 1 tracks which XMM registers
    /// hold copies of another (MOVAPS/MOVUPS/MOVDQA DN, B; forgotten at a write to either, an
    /// instruction whose XMM writes it does not know, and every join), so SHUFPS DN, B with DN a
    /// copy of B, or B itself, is a permute of B alone; single-source permutes (SHUFPS, PSHUFD)
    /// take one NEON permute that matches the most lanes (DUP, EXT, REV64, ZIP/UZP/TRN) plus an
    /// INS per other lane instead of four INS and a MOV; an aligned 16-byte access with a
    /// displacement that is a multiple of 16 checks the base's alignment and keeps the
    /// displacement in the access. Off (default): generated code is word for word what it was.
    /// The engine turns it on unless `VMMATE_X86_SHUF1=0`.
    pub shuf_single: bool,
    /// FLAGX (docs/designs/x86-flags2.md "FLAGX"): under [`Self::flags2`], the record
    /// of an 8/16-bit CMP or TEST stays pending too, and so does the record of a CMP or TEST
    /// whose first operand is memory (the loaded value kept in FS1) and of an ADD, SUB or CMP
    /// whose second operand is memory (kept in FS2). Off (default): FLAGS2 takes the 32/64-bit
    /// register and immediate forms alone. The engine turns it on unless `VMMATE_X86_FLAGX=0`.
    pub flagx: bool,
    /// NZCV-CARRIER: at every tier-1 block edge the
    /// arithmetic flags are in host NZCV (N = SF, Z = ZF, C = NOT CF, V = OF), PF's source in
    /// FRES and AF's in FS1 (bit 4 of FS1 ^ FRES), instead of the lazy record; the record form
    /// of that state is the lazy kind `crate::flags::NZCV`. Effective through
    /// [`Self::carrier_on`] (needs FEAT_FlagM). Off (default): generated code is word for word
    /// what it was. The engine turns it on for i386 guests and leaves it off for x64 guests
    /// unless `VMMATE_X86_NZCV_CARRIER` is set (`=0` off, `=1` on).
    pub nzcv_carrier: bool,
    /// NZCV-CARRIER CARRIER_REC: with the carrier on, a pending FLAGS2 ADD/SUB/CMP
    /// whose flags reach a RET is not written as the lazy record: it goes to the carrier form
    /// at once (C's sense, PF's source in FRES, AF's in FS1: bit 4 alone), kept across the
    /// register moves, LEA, PUSH and POP before the RET, with the state records in
    /// `FlagsAt::Nzcv` form. Off (default): generated code is word for word what it was.
    /// The engine turns it on unless `VMMATE_X86_CARRIER_REC=0`.
    pub carrier_rec: bool,
    /// OPT-X64 CARRIER_DYN_EXT: with the carrier on, [`translate::carrier_dynamic`]
    /// calls the shared register-only stub (`Stubs::carrier_dyn`) to convert 32/64-bit `SAR`,
    /// `ADD`, `SHL`, `DEC`, `INC` and `SHR` records (sharing [`translate::carrier_known`]'s word
    /// sequences) instead of falling through to `HostSlot::Materialize` (site 8); 8/16-bit forms
    /// of those kinds stay on the helper. Adds 3 inline words per `known == None` exit (`cbz` +
    /// `bl` + `cbnz`). Off (default): `carrier_dynamic` emits only `NZCV`, `SUB` and `LOGIC`,
    /// word for word what it was. The engine turns it on unless `VMMATE_X86_CARRIER_DYN_EXT=0`.
    pub carrier_dyn_ext: bool,
    /// OPT-X64 CARRIER_EDGE_TRIM: with the carrier on, removes provably redundant
    /// `mrs`/`msr nzcv` edge traffic: (a) on `Inl::Ret` (`CALLINL`), skips the hot-path
    /// `carrier_out` + `carrier_save` round-trip and converts on the cold `inl_miss` tail;
    /// (b) on `ycache_loop`/`mmx_warm` self-loop back edges whose head reads no flag and does
    /// not exit before an unelided full-`ARITH` flag writer, keeps the valid lazy record across
    /// the back edge and converts to the carrier once on loop exit; (b2) in `carrier_out`,
    /// skips `msr nzcv, x7` when `known == Some((NZCV, 8))` and host `NZCV` is provably
    /// untouched since `carrier_save`. Off (default): generated code is word for word what it
    /// was. The engine turns it on unless `VMMATE_X86_CARRIER_EDGE_TRIM=0`.
    pub carrier_edge_trim: bool,
    /// OPT-X64 MADDKEEP: PMADDUBSW (x264's SATD/Hadamard kernels multiply by one
    /// loop-invariant register, 10 % of x264's generated-code samples) as AND/USHR, two MULs and
    /// SQADD per 128-bit lane, with the multiplier's sign-extended even and odd bytes and the
    /// 0x00ff mask kept in scratch registers from one PMADDUBSW to the next when they are
    /// adjacent in one straight-line path and take the same register multiplier (the VEX forms
    /// AVXQ translates: 17 words for a 256-bit one, 10 when it reuses them). Off
    /// (default): generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_MADDKEEP=0`.
    pub maddubs_keep: bool,
    /// OPT-X64 MADDKEEP_WIDE: with [`Self::maddubs_keep`], keep the
    /// multiplier's sign-extended halves and 0x00ff mask across non-clobbering intervening
    /// instructions (`avx::mb_preserves`) instead of adjacent PMADDUBSWs only. Off in
    /// `Config::default()`; x64 on unless `VMMATE_X86_MADDKEEP_WIDE=0`; i386 off.
    pub maddubs_keep_wide: bool,
    /// OPT-X64 AVX2_FAST: `lanes3` in-place pool reuse, `l3_with`
    /// Pack/Pshufb/Psign/Phadd/Phsub lowering, single `mem_addr` + `ldp`/`stp q` for 256-bit
    /// vector loads/stores, and static `#GP` alignment-check elision on 32B-aligned RIP-relative
    /// constants in read-only image pages. Off in `Config::default()`; x64 on unless
    /// `VMMATE_X86_AVX2_FAST=0`; i386 off.
    pub avx2_fast: bool,
    /// OPT-X64 SAVECF_STUB: move `save_cf_body`'s dynamic ladder (unknown
    /// producer before `DEC`/`INC` with `CF` live out) out of line into the shared register-only
    /// JIT stub `Stubs::save_cf` (5 words inline vs ~189, zero `HostSlot::SaveCf` helper calls
    /// across every lazy kind and 1/2/4/8-byte width), and inline 32/64-bit `SHR` materialization
    /// in `materialize_flags_body` (eliminating `materialize site=1 SHR/4` helpers). Off in
    /// `Config::default()`; x64 on unless `VMMATE_X86_SAVECF_STUB=0`; i386 off.
    pub save_cf_stub: bool,
    /// OPT-X64 REPCHUNK (i386 too): forward REP MOVS /
    /// STOS move 64 bytes per iteration while at least 64 remain (MOVS only with source and destination
    /// 64 bytes or more apart), the element loop doing the rest (`Tr::string_chunks`). Off
    /// (default): generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_REPCHUNK=0`.
    pub rep_chunk: bool,
    /// OPT-X64 MMXV: within an MMX run, MMX registers' copies stay in the pool
    /// registers v24..v31 shared with the YMM upper halves' (translate/avx.rs `YCache`): a read
    /// of a held copy loads nothing, a write stores the vector register straight to
    /// `X87::exact_m` (written through: the state is exact after every instruction) and keeps it
    /// as the copy, and the 64-bit logic, add/sub and shifts run on NEON. The copies are forgotten
    /// wherever the YMM copies are, at x87 zone switches and before deferred runs. Off (default):
    /// generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_MMXV=0`.
    pub mmxv: bool,
    /// OPT-X64 SHUF2 (TRANSLATOR-GAP 6):
    /// a two-source SHUFPS that no one-word form covers moves each source's lane pair into a
    /// 64-bit half with one permute (or two INS), independently, and combines them in one word
    /// (`Asm::shuf2`), when that takes four words or fewer, instead of four INS chained
    /// through one register and a MOV. Off (default): generated code is word for word what it
    /// was. The engine turns it on unless `VMMATE_X86_SHUF2=0`.
    pub shuf_two: bool,
    /// OPT-X64 BLENDM (TRANSLATOR-GAP SSE4.1 2.7x): BLENDPS/PD and PBLENDW
    /// by an immediate taking two lanes or more whose byte mask is the same in both halves is
    /// one MOVI of the mask and one BIT, not an INS per lane chained through the destination.
    /// Off (default): generated code is word for word what it was. The engine turns it on
    /// unless `VMMATE_X86_BLENDM=0`.
    pub blend_mask: bool,
    /// OPT-X64 INTFAST (TRANSLATOR-GAP popcnt/lzcnt/tzcnt 2.0x, x64 div32
    /// 2.0x): TZCNT/LZCNT/POPCNT whose flags are dead read the source in place and write a
    /// 32/64-bit destination directly; DIV/IDIV r/m32 read the divisor in place, and DIV r/m32
    /// with EDX zero is one 32-bit UDIV (the 64-bit dividend otherwise, as before);
    /// IDIV r/m32 with EDX the sign extension of EAX (CDQ) one 32-bit SDIV, and every DIV/IDIV's
    /// rare paths (a wide dividend, #DE, the helper) out of line at the block's end, so the
    /// common case falls through with no taken branch (translate.rs `DivTail`). Off
    /// (default): generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_INTFAST=0`.
    pub int_fast: bool,
    /// ZEROIDIOM (AArch64 has no EOR-self zero idiom, so DIV after XOR
    /// EDX,EDX waited on the last remainder): XOR/SUB of a register with itself zero it first
    /// at every width (MOVZ for 32/64 bits; an AND of the low byte, word or AH..BH, the other
    /// bits merged), so nothing after reads the old value, and with dead flags nothing else
    /// is emitted; legacy SSE PXOR/XORPS/XORPD/PANDN/PSUB*/PCMPGT* of a register with itself
    /// is a MOVI #0. Off (default): generated code is word for word what it was. The engine
    /// turns it on unless `VMMATE_X86_ZEROIDIOM=0`.
    pub zero_idiom: bool,
    /// OPT-REPSTR REPBULK: REP MOVS / STOS of 1, 2, 4 or 8 bytes, forward and backward, in
    /// segments that each stay inside one 4 KiB page of the source and one of the destination
    /// (`Tr::string_bulk`): 64 bytes per iteration, overlapping pieces for the rest, the
    /// registers moved once per segment, a fault at a segment's start with x86's registers and
    /// fault address. Takes precedence over `rep_chunk`. Off (default): generated code is word
    /// for word what it was. The engine turns it on unless `VMMATE_X86_REPBULK=0`.
    pub rep_bulk: bool,
    /// OPT-NANACC2: a deferred run of float operations (translate/defer.rs)
    /// folds its checked results into two accumulators in turn, [`translate::NAN_ACC`] and
    /// [`translate::NAN_ACC2`] (both written by the run's first checked operation; FCMEQ + BIT
    /// per operation, never FMAX), folded by one FCMEQ + BSL at each check, so
    /// independent operations no longer wait on one accumulator chain.
    /// The NaN detection set and the rollback are unchanged; the run table marks such runs and
    /// the fault handler reads both registers. Off (default): generated code is word for word
    /// what it was. The engine turns it on unless `VMMATE_X86_NANACC2=0`.
    pub nan_acc2: bool,
    /// OPT-XLATE-RMW RMWPEND: under [`Self::flags2`], the record of an ADD, SUB, AND,
    /// OR or XOR of a 32/64-bit memory destination with a register or an immediate stays
    /// pending too (its loaded value and result saved into FS1 and FRES after its store, the
    /// instruction's last word that can fault; no TST for OR/XOR), and so does the record of
    /// INC and DEC of a 32/64-bit register or memory operand. CF that INC/DEC keep goes to
    /// RFLAGS by a load, BFI and store of the whole word (a narrower store would stall every
    /// wider reload of RFLAGS after it), and not at all when RFLAGS already holds it. Exact. Off
    /// (default): generated code is word for word what it was. The engine turns it on unless `VMMATE_X86_RMW_PEND=0`.
    pub rmw_pend: bool,
    /// I386-FSCOPE: under FLAGS2 ([`Self::flags2_on`]), a pending flag
    /// record crosses the CALLs and RETs whose other side the translation sees, instead of being
    /// written before every CALL and RET. [`FSCOPE_INL`]: an inlined CALL ([`Self::call_inline`];
    /// [`Self::call_inline_unit`] too once FLAGS2 runs in units, which it does not yet) is its push and an inlined callee's RET its pop and guard, so the
    /// record stays pending into the callee, whose first flag writer replaces it unwritten, and
    /// back out to the code after the CALL; the guard's miss (a return elsewhere: the flags cross
    /// it, as i386 code may read them) writes it on its own path. [`FSCOPE_CALL`]: a direct CALL keeps it
    /// through its push and writes it only when the callee reads a flag before writing them all
    /// (`Jit::live_in`, a possible fault there counted as a read). A fault in the push or the
    /// pop applies the pending record (statemap.rs), as at PUSH and POP. Returns and indirect
    /// calls that leave the translation still write it (their targets are unknown). Exact. 0 in
    /// `Config::default`; the engine sets [`fscope_switch`].
    pub fscope: u8,
    /// OPT-XLATE-RMW NARROW: 8/16-bit register forms without the merge sequences
    /// whose bits are dead: MOV of a low 8/16-bit register into one (a high byte too) is one
    /// BFI from the source register (no zero-extension first); ADD/SUB/AND/OR/XOR of 8/16-bit
    /// registers and immediates whose flags no one reads compute from the registers as they
    /// are (the result's low bits do not depend on the bits above) and insert; MOVZX/MOVSX from
    /// AH..BH into a 32/64-bit register is one UBFX/SBFX; SETcc of a low byte is AND (clear the
    /// byte, off the flags' path) and CINC instead of CSET and an insert. OPT-XLATE
    /// partial_reg_8_16 (the ALU forms, INC/DEC and NEG with flags dead): OR/XOR/AND of one with an immediate is one 64-bit
    /// operation on the guest register (the immediate in the field, AND's ones outside it; a MOV
    /// first when it does not encode), ADD/SUB of AH..BH with an immediate below 16 one ADD at bit
    /// 8 and a 16-bit insert, an AH..BH operand of an 8-bit ADD/SUB/AND/OR/XOR the second
    /// operand's LSR #8, INC/DEC/NEG from the register as it is, NOT one EOR of the field; MOV of
    /// one into itself is nothing, of AH..BH into a low byte one BFXIL, of zero one BFI from XZR;
    /// MOVSX into a 16-bit register one SXTB/SBFX and the insert. Exact. Off (default):
    /// generated code is word for word what it was. The engine turns it on unless `VMMATE_X86_NARROW=0`.
    pub narrow_fast: bool,
    /// OPT-XLATE-RMW FLAGSNZCV:
    /// under [`Self::carrier_on`], LAHF and PUSHF put the flags into the carrier
    /// (`Tr::carrier_out`, then its record form) and build AH or the pushed RFLAGS from host
    /// NZCV (C = NOT CF), FRES's parity and bit 4 of FS1 ^ FRES, with no dispatch over the lazy
    /// kind and no helper; SAHF and POPF (TF clear; TF set takes the helper) write a record of
    /// kind NZCV from the value (V the current OF for SAHF, kept when it is read) and set host
    /// NZCV, POPF storing the writable bits in RFLAGS as the interpreter does. Exact. Off
    /// (default): generated code is word for word what it was. The engine turns it on unless `VMMATE_X86_FLAGS_NZCV=0`.
    pub flags_nzcv: bool,
    /// OPT-XLATE-RMW SHLDFAST: SHLD/SHRD of 32/64 bits whose flags no one reads are
    /// one EXTR into a register destination for an immediate count, and four words with no
    /// branch for CL (the source's part shifted by one and by bits-1-count, so a count of zero
    /// leaves the destination). Exact. Off (default): generated code is word for word what it
    /// was. The engine turns it on unless `VMMATE_X86_SHLD_FAST=0`.
    pub shld_fast: bool,
    /// MXCSR's DAZ and FTZ go to Apple's AFPCR (s3_6_c15_c2_5), not FPCR.FZ/IDE ([`fpcr_stub`]'s
    /// [`FpMode::Afpcr`]): a host property, set by the embedder from [`probe_fp_host`] (FPCR.FZ
    /// inert and AFPCR present on a compatibility-mode thread), never a lever.
    /// Translated x87 zones then clear AFPCR beside FPCR (translate.rs x87_zone_body). Off: as
    /// before.
    pub afpcr: bool,
    /// OPT-X64 MMXWB: with [`Self::mmxv`], an MMX write inside a run stays only in
    /// its pool register while the instructions after it cannot fault, call out or leave (MMX
    /// forms on registers, LEA, NOP, register MOVs: translate/mmx.rs `Tr::mm_keeps`); any other
    /// instruction, every exit and path end, an x87 zone switch and a register's reuse store it
    /// first. Asynchronous captures (SuspendThread) land only at block entries and safe points,
    /// after a store. Off (default): generated code is word for word what it was. The engine
    /// turns it on unless `VMMATE_X86_MMXWB=0` (or `VMMATE_X86_MMXV=0`).
    pub mmxwb: bool,
    /// OPT-X64 MMXWARM: the back edge of a self-loop block that starts
    /// with a native MMX form and holds no x87, EMMS or other run-ending form branches past the
    /// MMX run prologue (the mode check, the tags store and the st_stale mark), to a suspend
    /// check of its own: the iteration before it left x87 in MMX state. Off (default):
    /// generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_MMXWARM=0`.
    pub mmx_warm: bool,
    /// OPT-X64 MMXR: with [`Self::mmxwb`], [`Self::statemap`] and
    /// [`Self::mmx_lazy`], unstored MMX values also stay in their pool registers across the
    /// MMX forms with memory operands and the integer forms that keep the pool (translate/avx.rs
    /// `ywb_keeps`): a fault in them finds the values through the instruction's state record
    /// (jit/statemap.rs `InsnState::mm_dirty`). Calls out, exits, helpers and x87 forms store
    /// them first; a translation whose rule does not hold goes again without. Off (default):
    /// generated code is word for word what it was. The engine turns it on unless
    /// `VMMATE_X86_MMXR=0`.
    pub mmxr: bool,
    /// OPT-X64 MMXLOOP (TGAP mmx_mixed): with [`Self::mmx_warm`] and [`Self::mmxr`],
    /// a warm loop head keeps the MMX copies its back edge holds in their pool registers: the
    /// cold entry loads them once after the run prologue, and the back edge moves or loads each
    /// into the register the head assumes (translate/mmx.rs `Tr::mm_reconcile`), instead of
    /// every iteration loading them from `exact_m` again. The copies are clean at the head (the
    /// back edge stores the unstored ones first). Off (default): generated code is word for word
    /// what it was. The engine turns it on unless `VMMATE_X86_MMXLOOP=0`.
    pub mmx_loop: bool,
    /// OPT-X64 S1 VRA: 14-register vector register allocator (`v18..v31`) for the YMM-upper and
    /// MMX caches (translate/avx.rs `YCache`). Off (default): generated code is word for word
    /// what it was (`v24..v31`). The engine turns it on unless `VMMATE_X86_VRA=0`.
    pub vra: bool,
    /// OPT-X64 LOOPSTEADY (docs/designs/x86-flags2.md): under [`Self::flags2`], a
    /// block that loops to its own entry with a record pending at its back edge, whose entry
    /// reads a flag (its first instruction can fault), runs its body once from the entry and
    /// then in a second copy translated from the back edge's state (the record still pending,
    /// MMX state kept), whose own back edge branches to the copy's head while it ends in that
    /// state: the record words and the entry's safe point and carrier save leave the loop. The
    /// copy checks for a suspend before its back edge (a cold stub writes the record and leaves
    /// through the entry's safe point). Every instruction of either copy has its state record,
    /// so EFLAGS at a fault stay exact. Bodies of at most [`LOOP_STEADY_MAX`] instructions,
    /// with no call, no x87, no deferred run, outside regions, units, single steps, block
    /// tracing and loop heads with YMM copies. Off (default): generated code is word for word
    /// what it was. The engine turns it on unless `VMMATE_X86_LOOPSTEADY=0`.
    pub loop_steady: bool,
    /// OPT-X64 BLOCKSIMD: a plain tier-1 block may go on past
    /// [`Self::max_block_insts`], up to this many guest instructions (at most
    /// [`BLOCK_SIMD_MAX`]), while one of its last 16 instructions has a vector operand and it
    /// holds no x87 instruction and no call (so no CALLINL site); see translate.rs
    /// `block_cap`. A block whose host code passes 32 KiB or loses a branch's reach is
    /// translated again at `max_block_insts`. 0 or anything up to `max_block_insts` (default:
    /// 0) is off: generated code is word for word what it was. The engine sets
    /// [`BLOCK_SIMD_DEFAULT`] unless `VMMATE_X86_BLOCKSIMD=0`.
    pub max_block_insts_simd: usize,
    /// OCTANE-JIT STAGE-JIT (docs/designs/x86-stage-jit.md, [`stage`]): an
    /// x64 miss or link outside any image (code a JIT wrote) that finds the translation lock
    /// busy is translated outside it, in a staging translator with this Config, and published
    /// under it once its pages are write-protected and every byte it read is compared with
    /// memory; a block another thread published meanwhile wins. Shapes no generated word. Off
    /// (default): such misses translate under the lock. The engine turns it on unless
    /// `VMMATE_X86_STAGE_JIT=0`.
    pub stage_jit: bool,
    /// Pre-translate atomic-adjacent blocks before publishing a miss `X` (`prelock`,
    /// docs/designs/x86-emulator.md 10.65): translates the nearby untranslated blocks around an
    /// atomic first, each under its own hold of the translation lock, then translates `X` last
    /// and links them, so no thread stalls between a check and its atomic exchange. Shapes no
    /// generated word. Off (default). The engine turns it on unless `VMMATE_X86_PRELOCK=0`.
    pub prelock: bool,
    /// OPT-OCTANE-JIT FALLSB (docs/designs/x86-fallsb.md): under
    /// [`Self::nzcv_into_jcc`], a fall-through superblock at every address: a Jcc whose taken
    /// side leaves the translation no longer ends it (the fall-through goes on up to
    /// [`Self::max_block_insts`], the taken edge leaves through its own link slot, as a Jcc of a
    /// chain does), outside x87, MMX, POPF and i386 direct native calls, single steps, entry
    /// checks, poll loops and native entries. Persisted as a block. Off (default): generated code
    /// is word for word what it was. The engine turns it on only with `VMMATE_X86_FALLSB=1` (off
    /// by default: on JVMs its larger translations fill the code cache 3-4x faster).
    pub fallsb: bool,
    /// OPT-OCTANE-JIT FALLSB_BACK: with [`Self::fallsb`], a Jcc back to the
    /// entry of a translation that went on past an earlier Jcc goes on too: a back edge inside the
    /// translation (`B.cond` to the entry's safe point, the translation loops), not at a head tier
    /// 2 can take. Off (default). The engine turns it on unless `VMMATE_X86_FALLSB_BACK=0`.
    pub fallsb_back: bool,
    /// OPT-OCTANE-JIT FALLSB_F2 (docs/designs/x86-fallsb.md): with
    /// [`Self::fallsb`] under [`Self::flags2`], a Jcc a superblock went on past whose taken side
    /// leaves through its own slot keeps the FLAGS2 record pending, as LOOPSTEADY's back edge does
    /// (exempt from [`Self::xlate_jcc`]'s canonical start): its taken exit writes the record when
    /// the target reads a flag, the fall-through goes on with it pending. Off (default): generated
    /// code is word for word what it was. The engine turns it on unless `VMMATE_X86_FALLSB_F2=0`.
    pub fallsb_f2: bool,
    /// FALLSB_CHURN (docs/designs/x86-fallsb.md §7): with [`Self::fallsb`],
    /// no superblock forms where code is rewritten often: at an entry whose host page saw
    /// [`FALLSB_REWRITES`] translations come back from other bytes after a write dropped them,
    /// within [`FALLSB_QUIET`] translations of the last one, nor outside a mapped image while
    /// translations made again after a write hold a quarter of the code cache. Decides block
    /// shape only. On (default); inert while FALLSB is off. The engine turns it on unless
    /// `VMMATE_X86_FALLSB_CHURN=0`.
    pub fallsb_churn: bool,
    /// OCTANE-JIT 2.1 part 2 (docs/designs/x86-smc-hold.md): with the threads' hit
    /// index ([`Self::lockfree_hits`], outside stale_scan and single_step), the shared indirect
    /// stub probes the index's set for a target the table misses and enters the block it finds
    /// instead of exiting to the dispatcher for it; a hit does not fill the table. Shapes only
    /// the stubs (never persisted), no block's words. Off (default). The engine turns it on
    /// unless `VMMATE_X86_IND_PROBE=0`.
    pub ind_probe: bool,
    /// OPT-OCTANE-FLAGS JCC_SINK: under [`Self::flags2`] without the NZCV carrier, a
    /// block-ending Jcc skips [`Self::xlate_jcc`]'s up-front canonicalisation when at most one
    /// edge reads flags, sinking the pending FLAGS2 record to the edge that reads it alone and
    /// keeping `statemap::check` green on the first pass (`STATEMAP_EAGER == 0`). Off in
    /// `Config::default()`; x64 default on in the engine unless `VMMATE_X86_JCC_SINK=0`, i386
    /// opt-in `=1` (also stands down under `nzcv_carrier`).
    pub jcc_sink: bool,
    /// OPT-OCTANE-FLAGS V8_CODEGEN: without the NZCV carrier, V8 hot-idiom codegen
    /// (S3.1 IMUL+JO NZCV fusion when both edges are flag-dead, S3.2 narrow 8-bit TEST/AND
    /// immediate fast paths, S3.3 TBZ/TBNZ/CBZ/CBNZ direct branches for elided bit/zero/sign
    /// tests). Off in `Config::default()`; x64 default on in the engine unless
    /// `VMMATE_X86_V8_CODEGEN=0`, i386 opt-in `=1` (also stands down under `nzcv_carrier`).
    pub v8_codegen: bool,
    /// OPT-OCTANE-FLAGS LAZY_FAULT_FLAGS: under [`Self::flags2`] +
    /// [`Self::statemap`], keeps `IMUL`, immediate shifts (`SHL`/`SHR`/`SAR`), and fused/non-fused
    /// `TEST`/`CMP` immediate producers lazy in surviving registers (with intra-block `mov`
    /// copy-alias) so fault-time `RFLAGS` is rebuilt in `statemap::apply_flags` without hot-path
    /// materialisation. Off (default): generated code is word for word what it was. The engine
    /// turns it on only with `VMMATE_X86_LAZY_FAULT_FLAGS=1`.
    pub lazy_fault_flags: bool,
    /// `VMMATE_X86_BCOND_EXACT` (default on in the engine unless `=0`): retarget
    /// conditional exits in [`Jit::patch_slot`] using the exact `B.cond` offset recorded at
    /// emission time (`Block::bcond_slots`) instead of only checking `slot - 8`.
    pub bcond_exact: bool,
    /// `VMMATE_X86_RET_HOIST` (default on in the engine unless `=0`): in
    /// `Op::Ret`, issue `ring_pop` (`ldp x9, x10, [x24], #16`) before `state_canon` and inline
    /// `carrier_out` (when no helper call or `exit_record` sits in between) so the ring load
    /// overlaps flag materialization.
    pub ret_hoist: bool,
    /// `VMMATE_X86_STUB_MAT` (default on in the engine unless `=0`): route
    /// `HostSlot::Materialize` calls to a pure-ARM64 `stubs.materialize` fast path (no GPR/XMM
    /// spill, no FPCR read, no Rust call) for common 32/64-bit lazy-flag kinds, falling through
    /// to `stubs.helper` for rare kinds and whenever `HELPER_PROFILE` is on.
    pub stub_mat: bool,
    /// `VMMATE_X86_LEAF_POLL` (default on in the engine unless `=0`): allow
    /// [`Jit::link_entry`] to skip the entry poll (`+8`) on a backward `BL` whose target is a
    /// straight-line `pure_ret_leaf` block (cycle-free; caller's loop back edge still polls).
    pub leaf_poll: bool,
    /// `VMMATE_X86_IC_MISS_TRIM` (default on in the engine unless `=0`): replace
    /// `ldr x17, [pc, #lit]; tbnz x17, #63, chk` on the IC miss path with a single `b chk` word
    /// patched to `NOP` on fill or OFF (B -> NOP is ARM ARM B2.2.5-safe), and omit the dead
    /// `data::EC_MAP` bitmap probe in `stub_indirect` on `bits32`.
    pub ic_miss_trim: bool,
    /// `VMMATE_X86_IC_CALLINL` (default on in the engine unless `=0`): on the
    /// first fill of a monomorphic `CallInd` IC whose target is a short leaf, recompile the
    /// non-unit caller block once with guarded leaf inlining (reusing `inl_leaf`).
    pub ic_callinl: bool,
    /// `VMMATE_X86_IC_CALLINL_DEOPT` (default 64 in the engine, `0` =
    /// off): per-site target-guard miss threshold after which a polymorphic guarded-inlined
    /// `CallInd` caller block is dropped and recompiled as a plain IC call with that site
    /// refused for future inlining. Setting `0` keeps translated block code byte-identical (no
    /// deopt words in blocks); the `enter` stub unconditionally saves `x4` at `FRAME_IC_MISS`
    /// and `FRAME` is 16 bytes larger.
    pub ic_callinl_deopt: u32,
}

/// Default per-site miss threshold for [`Config::ic_callinl_deopt`].
pub const IC_CALLINL_DEOPT_DEFAULT: u32 = 64;

/// [`Config::max_block_insts_simd`] in the engine (`VMMATE_X86_BLOCKSIMD` unset or `1`).
pub const BLOCK_SIMD_DEFAULT: usize = 256;
/// The largest [`Config::max_block_insts_simd`] (a larger value is taken as this).
pub const BLOCK_SIMD_MAX: usize = 512;

/// [`Config::max_block_insts_simd`] from `VMMATE_X86_BLOCKSIMD`'s value: unset or `1`
/// [`BLOCK_SIMD_DEFAULT`], `0` off, a number that many guest instructions (at most
/// [`BLOCK_SIMD_MAX`]); anything else [`BLOCK_SIMD_DEFAULT`].
pub fn block_simd_switch(v: Option<&str>) -> usize {
    match v.map(str::trim) {
        Some("0") => 0,
        Some(n) => n.parse::<usize>().map_or(BLOCK_SIMD_DEFAULT, |n| {
            if n == 1 {
                BLOCK_SIMD_DEFAULT
            } else {
                n.min(BLOCK_SIMD_MAX)
            }
        }),
        None => BLOCK_SIMD_DEFAULT,
    }
}

/// [`Config::loop_steady`]: the longest body (guest instructions) that gets a steady copy.
pub const LOOP_STEADY_MAX: usize = 64;

/// [`Config::call_inline_max`]'s default and its upper bound.
pub const CALL_INLINE_DEFAULT: u32 = 24;
pub const CALL_INLINE_MAX: u32 = 48;

/// [`Config::call_inline_big`]'s x64 engine default and upper bound (smallest clean cap
/// covering 91-instruction and 134-instruction AVX2 leaves).
pub const CALL_INLINE_BIG: u32 = 136;

/// [`Config::call_inline_big`]: live blocks holding a copy of one big leaf, at most.
pub const INL_COPIES_MAX: u16 = 16;

/// [`Config::region_max`] under `VMMATE_X86_REGION=1`.
pub const REGION_DEFAULT: usize = 256;
/// The largest region cap (`Config::region_max` above it is taken as this).
pub const REGION_MAX: usize = 1024;

/// [`Config::region_max`] from `VMMATE_X86_REGION`'s value: unset or `0` off, `1`
/// [`REGION_DEFAULT`], `1,<n>` n guest instructions (clamped to 16..=1024); anything else
/// off.
pub fn region_switch(v: Option<&str>) -> usize {
    match v.map(|v| v.split_once(',').unwrap_or((v, ""))) {
        Some(("1", "")) => REGION_DEFAULT,
        Some(("1", n)) => n
            .trim()
            .parse::<usize>()
            .map_or(0, |n| n.clamp(16, REGION_MAX)),
        _ => 0,
    }
}

/// [`Config::align`] (XPERF-D2PLACE, docs/designs/x86-align.md).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodeAlign {
    /// Blocks follow each other in 16-byte steps.
    #[default]
    Off,
    /// Loop heads start a 64-byte window.
    Loops,
    /// Every block does (at its loop head when it has one, else at its entry).
    All,
}

/// [`Config::align`] from `VMMATE_X86_ALIGN`'s value: `0` off, `all` every block, anything
/// else (unset included) loop heads.
pub fn align_switch(v: Option<&str>) -> CodeAlign {
    match v {
        Some("0") => CodeAlign::Off,
        Some("all") => CodeAlign::All,
        _ => CodeAlign::Loops,
    }
}

/// [`Config::unit_cap`] under `VMMATE_X86_UNIT=1` or `VMMATE_X86_FUNC=1`.
pub const UNIT_CAP_DEFAULT: u32 = 512;
/// The largest unit cap (`Config::unit_cap` above it is taken as this).
pub const UNIT_CAP_MAX: u32 = 2048;
/// Default [`Config::unit_heat`] on x64 (`VMMATE_X86_UNIT_HEAT`): > `tier2_heat` (8) so tier 2
/// always profiles loops before an outer loop tiers up into a unit, while filtering cold 1-trip
/// loops (Octane/ImageGlass).
pub const UNIT_HEAT_DEFAULT: u16 = 16;
/// Maximum tracked hot-entry unit heat counters before resetting (`Jit::unit_heat_map`).
const UNIT_HEAT_MAX: usize = 4096;

/// The TIER3 switches as the engine reads them (vmmate-xtajit's `config_from_env` through
/// [`func_from`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FuncSwitches {
    pub statemap: bool,
    pub flags2: bool,
    pub ywb: bool,
    pub unit_cap: u32,
}

/// The TIER3 switches from the values of `VMMATE_X86_FUNC`, `_STATEMAP`, `_FLAGS2`, `_YWB` and
/// `_UNIT` (docs/designs/x86-tier3.md):
/// - `FUNC=0` turns all four off, whatever else is set;
/// - each switch is on at `1` (UNIT also `1,<n>`, the cap clamped to 16..=[`UNIT_CAP_MAX`]), or
///   under `FUNC=1` unless it is `0` itself; any other value is off;
/// - FLAGS2 and YWB are off without STATEMAP;
/// - UNIT's cap is [`UNIT_CAP_DEFAULT`] unless its own value names one.
pub fn func_from(
    func: Option<&str>,
    statemap: Option<&str>,
    flags2: Option<&str>,
    ywb: Option<&str>,
    unit: Option<&str>,
) -> FuncSwitches {
    let all = match func {
        Some("0") => return FuncSwitches::default(),
        Some("1") => true,
        _ => false,
    };
    let on = |v: Option<&str>| v == Some("1") || (all && v != Some("0"));
    let statemap = on(statemap);
    let unit_cap = match unit.map(|v| v.split_once(',').unwrap_or((v, ""))) {
        Some(("1", "")) => UNIT_CAP_DEFAULT,
        Some(("1", n)) => n
            .trim()
            .parse::<u32>()
            .map_or(0, |n| n.clamp(16, UNIT_CAP_MAX)),
        Some(("0", _)) => 0,
        _ if all => UNIT_CAP_DEFAULT,
        _ => 0,
    };
    FuncSwitches {
        statemap,
        flags2: statemap && on(flags2),
        ywb: statemap && on(ywb),
        unit_cap,
    }
}

/// [`Config::fscope`]: inlined CALLs and RETs keep a pending flag record.
pub const FSCOPE_INL: u8 = 1;
/// [`Config::fscope`]: a direct CALL writes a pending record only when its callee reads a flag.
pub const FSCOPE_CALL: u8 = 2;
/// Every [`Config::fscope`] lever.
pub const FSCOPE_ALL: u8 = FSCOPE_INL | FSCOPE_CALL;

/// `VMMATE_X86_FSCOPE` as the engine reads it ([`Config::fscope`]).
pub fn fscope_switch() -> u8 {
    fscope_from(std::env::var("VMMATE_X86_FSCOPE").ok().as_deref())
}

/// [`fscope_switch`]'s rule over a value: unset or `1` every lever (default on, the 27 Nov
/// ship-ON rule), `0` none (the kill switch), else a comma list of `inl` and `call`; an unknown
/// name turns the whole switch off.
pub fn fscope_from(v: Option<&str>) -> u8 {
    let v = match v {
        Some("0") => return 0,
        None | Some("1") => return FSCOPE_ALL,
        Some(v) => v,
    };
    let mut m = 0;
    for n in v.split(',').map(str::trim) {
        m |= match n {
            "inl" => FSCOPE_INL,
            "call" => FSCOPE_CALL,
            _ => return 0,
        };
    }
    m
}

/// [`Config::avxq`]: MMX forms of the SSSE3 group, PSADBW/PMULHW/PMADDWD on MMX and
/// PHMINPOSUW translated natively instead of through the interpreter helper; VPMADDUBSW and
/// VPBLENDW by shorter sequences.
pub const AVXQ_FORMS: u8 = 1;
/// [`Config::avxq`]: VEX integer lane operations as three-operand NEON on the pinned and pool
/// registers (no copy of vvvv into a scratch register first).
pub const AVXQ_LANES: u8 = 2;
/// [`Config::avxq`]: YMM upper-half stores of register-only VEX forms deferred to the next
/// instruction that can fault, call out or leave (translate/avx.rs `YCache::dirty`).
pub const AVXQ_DEFER: u8 = 4;
/// Every [`Config::avxq`] lever.
pub const AVXQ_ALL: u8 = AVXQ_FORMS | AVXQ_LANES | AVXQ_DEFER;

/// `VMMATE_X86_AVXQ` as the engine reads it ([`Config::avxq`]).
pub fn avxq_switch() -> u8 {
    avxq_from(std::env::var("VMMATE_X86_AVXQ").ok().as_deref())
}

/// [`avxq_switch`]'s rule over a value: unset or `1` every lever (default on since the XPERF
/// flips: x264's quick bench, CPU time 1.37x), `0` none (the kill switch), else a comma list
/// of `forms`, `lanes`, `defer`; an unknown name turns the whole switch off and says so
/// once on stderr.
pub fn avxq_from(v: Option<&str>) -> u8 {
    static NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let v = match v {
        Some("0") => return 0,
        None | Some("1") => return AVXQ_ALL,
        Some(v) => v,
    };
    let mut set = 0;
    for n in v.split(',') {
        set |= match n.trim() {
            "forms" => AVXQ_FORMS,
            "lanes" => AVXQ_LANES,
            "defer" => AVXQ_DEFER,
            _ => {
                if !NOTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("vmmate-x86: VMMATE_X86_AVXQ={v:?} not recognised: off");
                }
                return 0;
            }
        };
    }
    set
}

impl Default for Config {
    fn default() -> Self {
        Config {
            tso: Tso::None,
            max_block_insts: 64,
            tso_stack_exempt: true,
            exact_nan: true,
            nan_defer: true,
            back_edge_checks: true,
            exact_de: false,
            x87_fz_fast: false,
            x87_carry: false,
            x87_pe_sticky: false,
            x87_vcache: false,
            x87_screen_run: false,
            x87_f64: false,
            x87_reduced: false,
            x87_pc64: false,
            x87_kept: false,
            x87_range: false,
            x87_static: false,
            x87_static_arith: false,
            x87_splits: false,
            x87_short: false,
            x87_g1: false,
            x87_neon: false,
            x87_neon_jcc: false,
            x87_neon_zone: false,
            x87_neon_fcomi: false,
            x87_fpcr_free: false,
            x87_window: false,
            x87_count_joins: false,
            vec_fence: false,
            vec_plain: false,
            inline_ec: false,
            ec_ret_slot: false,
            native_fpcr: false,
            fp_exceptions: crate::fpx::Switch::On,
            link: true,
            thread_jumps: true,
            bits32: false,
            trace_blocks: false,
            interp_only: false,
            count_insns: false,
            direct_native: true,
            direct_continue: true,
            flags_through_calls: false,
            x64_flags_calls: true,
            x64_heap: true,
            fault_flags: false,
            split_lock_exact: true,
            split_asym: false,
            call_cont: false,
            call_next: false,
            cf_into_incdec: false,
            ycache_loop: false,
            given_up_checks: false,
            check_every_block: false,
            check_keeps_inline_stubs: false,
            stale_scan: false,
            lock_spin: 0,
            block_spin: 0,
            spinwait: false,
            tsc_shift: 0,
            pause_isb: false,
            prefetch: false,
            fence_lite: true,
            rdtsc_plain: false,
            lock_inline: true,
            lock_faultsplit: true,
            afp: false,
            nzcv_into_jcc: false,
            x87_zone_links: false,
            native_forms: false,
            maskmov_inline: false,
            ic_calls: false,
            ic_jumps: false,
            count_ind: false,
            single_step: false,
            tier2: 0,
            tier2_heat: 1,
            tier2_span: 0,
            tier2_budget: 0,
            tier2_i386: false,
            ec_count_off: 0,
            jitapp: false,
            smc_trim: false,
            park_range: false,
            dispatch2: false,
            region_max: 0,
            avxq: 0,
            align: CodeAlign::Off,
            mmx_lazy: false,
            flag_inline: false,
            push_index: false,
            t2_poll: false,
            t2_ret_fwd: false,
            call_lit: false,
            ring_fault: false,
            ring_keep: false,
            cc128: false,
            cache_units: 0,
            cache_reclaim: false,
            cache_bytes: 0,
            xlate_pool: true,
            xlate_jcc: true,
            lockfree_hits: true,
            addr32_fold: false,
            addr32_carry: false,
            statemap: false,
            statemap_shadow: false,
            flags2: false,
            ywb: false,
            unit_cap: 0,
            unit_flags2: false,
            unit_heat: 0,
            call_inline: false,
            call_inline_max: CALL_INLINE_DEFAULT,
            call_inline_big: 0,
            call_inline_tail: false,
            call_inline_unit: false,
            call_inline_x87: false,
            tier2_func: false,
            t2func_hot: T2FUNC_HOT_DEFAULT,
            t2func_k: T2FUNC_K_DEFAULT,
            t2func_callout: false,
            t2func_icall: false,
            t2func_ret: false,
            simd_lower: false,
            shuf_single: false,
            flagx: false,
            nzcv_carrier: false,
            carrier_rec: false,
            carrier_dyn_ext: false,
            carrier_edge_trim: false,
            maddubs_keep: false,
            maddubs_keep_wide: false,
            avx2_fast: false,
            save_cf_stub: false,
            rep_chunk: false,
            mmxv: false,
            shuf_two: false,
            blend_mask: false,
            int_fast: false,
            zero_idiom: false,
            rep_bulk: false,
            nan_acc2: false,
            rmw_pend: false,
            fscope: 0,
            narrow_fast: false,
            flags_nzcv: false,
            shld_fast: false,
            afpcr: false,
            mmxwb: false,
            mmx_warm: false,
            mmxr: false,
            mmx_loop: false,
            vra: false,
            loop_steady: false,
            max_block_insts_simd: 0,
            stage_jit: false,
            prelock: false,
            fallsb: false,
            fallsb_back: false,
            ind_probe: false,
            fallsb_f2: false,
            fallsb_churn: true,
            jcc_sink: false,
            v8_codegen: false,
            lazy_fault_flags: false,
            bcond_exact: false,
            ret_hoist: false,
            stub_mat: false,
            leaf_poll: false,
            ic_miss_trim: false,
            ic_callinl: false,
            ic_callinl_deopt: IC_CALLINL_DEOPT_DEFAULT,
        }
    }
}

impl Config {
    /// Bytes of each code cache this configuration's translator maps ([`Config::cc128`]).
    pub(crate) fn cache_size(&self) -> usize {
        if self.cache_bytes != 0 {
            (self.cache_bytes.max(4 << 20) + 0x3fff) & !0x3fff
        } else if self.cc128 {
            CACHE_SIZE_CC128
        } else {
            CACHE_SIZE
        }
    }

    /// Loops of this translator's code tier up ([`Config::tier2`]; 32-bit code only with
    /// [`Config::tier2_i386`]).
    pub(crate) fn t2_on(&self) -> bool {
        self.tier2 != 0 && (!self.bits32 || self.tier2_i386)
    }

    /// [`Config::tier2_func`] in force: with tier 2 on for this code.
    pub(crate) fn t2f_on(&self) -> bool {
        self.tier2_func && self.t2_on()
    }

    /// [`Config::t2func_callout`] in force: under [`Self::t2f_on`], and with
    /// [`Config::call_cont`], which keeps a thread's return ring across exits (without it a
    /// call-out's ring entry would rarely survive the callee's first exit).
    pub(crate) fn t2f_callout_on(&self) -> bool {
        self.t2f_on() && self.t2func_callout && self.call_cont
    }

    /// [`Config::t2func_icall`] in force: under [`Self::t2f_callout_on`].
    pub(crate) fn t2f_icall_on(&self) -> bool {
        self.t2f_callout_on() && self.t2func_icall
    }

    /// [`Config::t2func_ret`] in force: under [`Self::t2f_on`].
    pub(crate) fn t2f_ret_on(&self) -> bool {
        self.t2f_on() && self.t2func_ret
    }

    /// [`Config::flags2`], which counts only with [`Config::statemap`].
    #[allow(dead_code, reason = "TIER3 stage 1 interface: WP-B reads it")]
    pub(crate) fn flags2_on(&self) -> bool {
        self.statemap && self.flags2
    }

    /// [`Config::ind_probe`] where the threads read the hit index ([`Jit::hits_for_threads`]'s
    /// conditions, fixed per Jit).
    pub(crate) fn ind_probe_on(&self) -> bool {
        self.ind_probe && self.lockfree_hits && !self.stale_scan && !self.single_step
    }

    /// [`Config::nzcv_carrier`] where the host has FEAT_FlagM (CFINV, RMIF).
    pub(crate) fn carrier_on(&self) -> bool {
        self.nzcv_carrier && has_flagm()
    }

    /// Whether generated code may leave a torn lazy-flag record (`FOP/FRES/FS1/FS2`) or
    /// uninitialized carrier on statically dead paths: `nzcv_carrier` (`carrier_known` mutates
    /// `FS1` in place, and dead entries skip `carrier_save`) or `flags2` under `fault_flags`.
    /// Never true under `interp_only` (every instruction runs in the interpreter).
    pub(crate) fn may_tear(&self) -> bool {
        !self.interp_only && (self.carrier_on() || (self.flags2_on() && self.fault_flags))
    }

    /// [`Config::ywb`], which counts only with [`Config::statemap`].
    #[allow(dead_code, reason = "TIER3 stage 1 interface: WP-C reads it")]
    pub(crate) fn ywb_on(&self) -> bool {
        self.statemap && self.ywb
    }

    /// The stubs' DMB on returns from native code under [`Config::split_lock_exact`]: left out
    /// with [`Config::split_asym`] where the host has the stopper's barrier.
    fn split_dmb(&self) -> bool {
        self.split_lock_exact && !(self.split_asym && crate::mem::split_asym_ready())
    }

    /// The control-transfer and flag levers (x86-emulator.md 10.47) named in `list`
    /// (comma-separated: flags_calls, call_cont, call_next, cf_incdec, ycache_loop, nzcv_jcc,
    /// zone_links, native_forms, maskmov, all: the first four, or every: all nine; and the inline caches
    /// of x86-emulator.md 10.48, which `every` leaves off: ic_calls, ic_jumps, ic: both) switched
    /// on, and x64_flags_calls_off switched off (the x64 ABI rule as an A/B arm); also
    /// fp_exceptions (`Config::fp_exceptions` = 1), fault_flags (`Config::fault_flags`) and
    /// split_lock_exact (`Config::split_lock_exact`), A/B arms never part of `every`; None for
    /// an unknown name.
    pub fn with_levers(mut self, list: &str) -> Option<Config> {
        for n in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            match n {
                "flags_calls" => self.flags_through_calls = true,
                "call_cont" => self.call_cont = true,
                "call_next" => self.call_next = true,
                "cf_incdec" => self.cf_into_incdec = true,
                "ycache_loop" => self.ycache_loop = true,
                "nzcv_jcc" => self.nzcv_into_jcc = true,
                "zone_links" => self.x87_zone_links = true,
                "native_forms" => self.native_forms = true,
                "maskmov" => self.maskmov_inline = true,
                // XPERF-FLAGINL (Config::flag_inline); never part of "every"
                "flaginl" => self.flag_inline = true,
                // XLAT-2X PUSHIDX (Config::push_index); never part of "every"
                "pushidx" => self.push_index = true,
                // XLAT-LINK (Config::t2_poll, Config::t2_ret_fwd); never part of "every"
                "t2poll" => self.t2_poll = true,
                "t2retfwd" => self.t2_ret_fwd = true,
                "calllit" => self.call_lit = true,
                "ringfault" => self.ring_fault = true,
                // RING-KEEP (Config::ring_keep); never part of "every"
                "ringkeep" => self.ring_keep = true,
                // XPERF-CC128 (Config::cc128); never part of "every"
                "cc128" => self.cc128 = true,
                // XPERF-RECLAIM (Config::cache_reclaim); never part of "every"
                "reclaim" => self.cache_reclaim = true,
                // XPERF-ADDR32FOLD (Config::addr32_fold); never part of "every"
                "addr32fold" => self.addr32_fold = true,
                // ADDR32CARRY (Config::addr32_carry); never part of "every"
                "addr32carry" => self.addr32_carry = true,
                // the x87 switches xtajit turns on by default (x86-emulator.md 10.43-10.45), and
                // the double runs (docs/designs/x86-x87-f64.md); never part of "every"
                "x87_t1" => {
                    self.x87_carry = true;
                    self.x87_pe_sticky = true;
                    self.x87_vcache = true;
                    self.x87_screen_run = true;
                }
                "x87_f64" => self.x87_f64 = true,
                "x87_reduced" => self.x87_reduced = true,
                "x87_pc64" => self.x87_pc64 = true,
                "x87_kept" => self.x87_kept = true,
                "x87_range" => self.x87_range = true,
                "x87_static" => self.x87_static = true,
                "x87_static_arith" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                }
                "x87_short" => {
                    self.x87_static = true;
                    self.x87_short = true;
                }
                "x87_g1" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                    self.x87_g1 = true;
                }
                "x87_neon" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                    self.x87_g1 = true;
                    self.x87_neon = true;
                }
                "x87_neon_jcc" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                    self.x87_g1 = true;
                    self.x87_neon = true;
                    self.x87_neon_jcc = true;
                }
                "x87_neon_zone" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                    self.x87_g1 = true;
                    self.x87_neon = true;
                    self.x87_range = true;
                    self.x87_neon_zone = true;
                }
                "x87_neon_fcomi" => {
                    self.x87_static = true;
                    self.x87_static_arith = true;
                    self.x87_g1 = true;
                    self.x87_neon = true;
                    self.x87_neon_fcomi = true;
                }
                // Config::x87_fpcr_free
                "x87_fpcrfree" => self.x87_fpcr_free = true,
                // Config::x87_window
                "x87_window" => self.x87_window = true,
                "ic_calls" => self.ic_calls = true,
                "ic_jumps" => self.ic_jumps = true,
                "ic" => {
                    self.ic_calls = true;
                    self.ic_jumps = true;
                }
                // tier-1 local regions at their default cap (docs/designs/x86-region-tier1.md);
                // not part of "every"
                "region" => self.region_max = REGION_DEFAULT,
                // function units at another cap (`unit:64`, `unit:2048`: the forced corpora's
                // caps)
                _ if n.starts_with("unit:") => {
                    self.unit_cap = n[5..].parse::<u32>().ok()?.clamp(16, UNIT_CAP_MAX);
                }
                // the one lever that turns something off: the Windows x64 ABI rule (flags dead
                // at x64 calls and returns) as cf_bench's old-rule arm; never part of "every"
                "x64_flags_calls_off" => self.x64_flags_calls = false,
                "fp_exceptions" => self.fp_exceptions = crate::fpx::Switch::On,
                // Config::fp_exceptions is on by default: its switch-off arm (=0)
                "fp_exceptions_off" => self.fp_exceptions = crate::fpx::Switch::Off,
                // Config::fault_flags as an A/B arm (cf_bench prices it); never part of "every"
                "fault_flags" => self.fault_flags = true,
                // Config::split_lock_exact (audit B5), for the gate's code-identity dumps
                "split_lock_exact" => self.split_lock_exact = true,
                // Config::split_asym; never part of "every"
                "split_asym" => self.split_asym = true,
                // Config::lock_faultsplit is on by default: its switch-off arm (=0)
                "lock_faultsplit_off" => self.lock_faultsplit = false,
                // not a codegen lever (never part of "every"): the smc tests run with it on to
                // check revived blocks (XPERF-JITAPP)
                "jitapp" => self.jitapp = true,
                // OCTANE-JIT 1.1 (Config::smc_trim); not a codegen lever, never part of "every"
                "smc_trim" => self.smc_trim = true,
                // OCTANE-JIT 1.2 (Config::park_range); not a codegen lever, never part of "every"
                "park_range" => self.park_range = true,
                // tier 2 (32 profiled iterations) and its i386 switch: measurement arms of
                // cf_bench, never part of "all" or "every"
                "tier2" => self.tier2 = self.tier2.max(32),
                "tier2_i386" => self.tier2_i386 = true,
                // XPERF-DISPATCH (docs/designs/x86-dispatch2.md); never part of "every"
                "dispatch2" => self.dispatch2 = true,
                // XPERF-AVX (Config::avxq): never part of "every"
                "avxq" => self.avxq = AVXQ_ALL,
                // XPERF-D2PLACE (Config::align): never part of "every"
                "align" => self.align = CodeAlign::Loops,
                "align_all" => self.align = CodeAlign::All,
                // XPERF-MMXLAZY (Config::mmx_lazy): never part of "every"
                "mmx_lazy" => self.mmx_lazy = true,
                // SPIN-THREADS (Config::spinwait): never part of "every"
                "spinwait" => self.spinwait = true,
                // TSC-PAUSE (Config::pause_isb; Config::tsc_shift comes from xtajit only, with
                // the process-wide shift): never part of "every"
                "pause_isb" => self.pause_isb = true,
                // Config::prefetch: never part of "every"
                "prefetch" => self.prefetch = true,
                // Config::rdtsc_plain: never part of "every"
                "rdtsc_plain" => self.rdtsc_plain = self.fence_lite,
                // Config::afp (FEAT_AFP hosts only): never part of "every"
                "afp" => self.afp = has_afp() && !self.native_fpcr,
                // TIER3 (docs/designs/x86-tier3.md; flags2 and ywb count only with statemap);
                // never part of "all" or "every"
                "statemap" => self.statemap = true,
                // (test hook of statemap; not part of "every")
                "statemap_shadow" => {
                    self.statemap = true;
                    self.statemap_shadow = true;
                }
                "flags2" => self.flags2 = true,
                "ywb" => self.ywb = true,
                "unit" => self.unit_cap = UNIT_CAP_DEFAULT,
                "unit_flags2" => self.unit_flags2 = true,
                "unit_heat" => self.unit_heat = UNIT_HEAT_DEFAULT,
                // CALLINL (Config::call_inline); never part of "every"
                "callinl" => self.call_inline = true,
                "callinl_big" => self.call_inline_big = CALL_INLINE_BIG,
                "callinl_tail" => self.call_inline_tail = true,
                // CALLINL-U and CALLINL-X87; never part of "every"
                "callinl_unit" => self.call_inline_unit = true,
                "callinl_x87" => self.call_inline_x87 = true,
                // HOT-TIER stage B; never part of "every" (it needs tier 2)
                "t2func" => self.tier2_func = true,
                "t2func_callout" => {
                    self.tier2_func = true;
                    self.t2func_callout = true;
                }
                // HOT-TIER stage B+; never part of "every"
                "t2func_icall" => {
                    self.tier2_func = true;
                    self.t2func_callout = true;
                    self.t2func_icall = true;
                }
                "t2func_ret" => {
                    self.tier2_func = true;
                    self.t2func_ret = true;
                }
                // SIMDLOWER (Config::simd_lower); never part of "every"
                "simdlower" => self.simd_lower = true,
                // XLAT-2X SHUF1 (Config::shuf_single); never part of "every"
                "shuf1" => self.shuf_single = true,
                // FLAGX (Config::flagx); never part of "every"
                "flagx" => self.flagx = true,
                // NZCV-CARRIER (Config::nzcv_carrier); never part of "every"
                "nzcv_carrier" => self.nzcv_carrier = true,
                // CARRIER_REC (Config::carrier_rec); never part of "every"
                "carrier_rec" => self.carrier_rec = true,
                // OPT-X64 CARRIER_DYN_EXT (Config::carrier_dyn_ext); never part of "every"
                "carrier_dyn_ext" => self.carrier_dyn_ext = true,
                // OPT-X64 CARRIER_EDGE_TRIM (Config::carrier_edge_trim); never part of "every"
                "carrier_edge_trim" => self.carrier_edge_trim = true,
                // OPT-X64 MADDKEEP (Config::maddubs_keep); never part of "every"
                "maddkeep" => self.maddubs_keep = true,
                "maddkeep_wide" => self.maddubs_keep_wide = true,
                "avx2_fast" => self.avx2_fast = true,
                "savecf_stub" => self.save_cf_stub = true,
                // OPT-X64 REPCHUNK (Config::rep_chunk); never part of "every"
                "repchunk" => self.rep_chunk = true,
                // OPT-X64 MMXV (Config::mmxv); never part of "every"
                "mmxv" => self.mmxv = true,
                // OPT-X64 SHUF2 (Config::shuf_two); never part of "every"
                "shuf2" => self.shuf_two = true,
                // OPT-X64 BLENDM (Config::blend_mask); never part of "every"
                "blendm" => self.blend_mask = true,
                // OPT-X64 INTFAST (Config::int_fast); never part of "every"
                "intfast" => self.int_fast = true,
                // ZEROIDIOM (Config::zero_idiom); never part of "every"
                "zeroidiom" => self.zero_idiom = true,
                // OPT-REPSTR REPBULK (Config::rep_bulk); never part of "every"
                "repbulk" => self.rep_bulk = true,
                // OPT-NANACC2 (Config::nan_acc2); never part of "every"
                "nanacc2" => self.nan_acc2 = true,
                // OPT-XLATE-RMW RMWPEND (Config::rmw_pend); never part of "every"
                "rmw_pend" => self.rmw_pend = true,
                // I386-FSCOPE (Config::fscope, both levers); never part of "every"
                "fscope" => self.fscope = FSCOPE_ALL,
                "fscope_inl" => self.fscope |= FSCOPE_INL,
                "fscope_call" => self.fscope |= FSCOPE_CALL,
                // OPT-XLATE-RMW NARROW (Config::narrow_fast); never part of "every"
                "narrow" => self.narrow_fast = true,
                // OPT-XLATE-RMW FLAGSNZCV (Config::flags_nzcv); never part of "every"
                "flags_nzcv" => self.flags_nzcv = true,
                // OPT-XLATE-RMW SHLDFAST (Config::shld_fast); never part of "every"
                "shld_fast" => self.shld_fast = true,
                // OPT-X64 MMXWB (Config::mmxwb, with mmxv); never part of "every"
                "mmxwb" => self.mmxwb = true,
                // OPT-X64 MMXWARM (Config::mmx_warm); never part of "every"
                "mmxwarm" => self.mmx_warm = true,
                // OPT-X64 MMXR (Config::mmxr, with mmxv, mmxwb, statemap, mmx_lazy); never part
                // of "every"
                "mmxr" => self.mmxr = true,
                // OPT-X64 MMXLOOP (Config::mmx_loop, with mmx_warm and mmxr); never part of
                // "every"
                "mmxloop" => self.mmx_loop = true,
                // OPT-X64 S1 VRA (Config::vra); never part of "every"
                "vra" => self.vra = true,
                // OPT-X64 LOOPSTEADY (Config::loop_steady); never part of "every"
                "loop_steady" => self.loop_steady = true,
                // OPT-X64 BLOCKSIMD (Config::max_block_insts_simd); never part of "every"
                "blocksimd" => self.max_block_insts_simd = BLOCK_SIMD_DEFAULT,
                // OCTANE-JIT STAGE-JIT (Config::stage_jit); never part of "every"
                "stage_jit" => self.stage_jit = true,
                // Pre-translate atomic-adjacent blocks (Config::prelock); never part of "every"
                "prelock" => self.prelock = true,
                // OPT-OCTANE-JIT FALLSB (Config::fallsb, which acts under nzcv_into_jcc, on with
                // it) and FALLSB_BACK (Config::fallsb_back); never part of "every"
                "fallsb" => {
                    self.fallsb = true;
                    self.nzcv_into_jcc = true;
                }
                "fallsb_back" => self.fallsb_back = true,
                // OPT-OCTANE-JIT FALLSB_F2 (Config::fallsb_f2); never part of "every"
                "fallsb_f2" => self.fallsb_f2 = true,
                // OCTANE-JIT 2.1 part 2 (Config::ind_probe); never part of "every"
                "ind_probe" => self.ind_probe = true,
                // OPT-OCTANE-FLAGS: JCC_SINK, V8_CODEGEN, LAZY_FAULT_FLAGS; never part of "every"
                "jcc_sink" => self.jcc_sink = true,
                "v8_codegen" => self.v8_codegen = true,
                "lazy_fault_flags" => self.lazy_fault_flags = true,
                // joins (J2b, J2a, J1a, J2d, J3b, J4); never part of "every"
                "bcond_exact" => self.bcond_exact = true,
                "ret_hoist" => self.ret_hoist = true,
                "stub_mat" => self.stub_mat = true,
                "leaf_poll" => self.leaf_poll = true,
                "ic_miss_trim" => self.ic_miss_trim = true,
                "ic_callinl" => self.ic_callinl = true,
                "all" => {
                    self = self.with_levers("flags_calls,call_cont,call_next,cf_incdec")?;
                }
                "every" => {
                    self = self
                        .with_levers("all,ycache_loop,nzcv_jcc,zone_links,native_forms,maskmov")?;
                }
                _ => return None,
            }
        }
        Some(self)
    }
}

/// Counters for benchmarks and the status/census surfaces.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub blocks: u64,
    pub guest_insts: u64,
    /// Instructions executed through the interpreter helper (not translated).
    pub helper_insts: u64,
    /// Blocks translated whose x64 CALL or RET end keeps flags live only under
    /// Config::x64_flags_calls: each pays its last flag producers' lazy-flags store
    /// (a few register moves) that the Windows x64 ABI rule left out. Fresh translations only.
    pub flags_call_blocks: u64,
    pub host_bytes: u64,
    /// Returns to the Rust dispatcher.
    pub dispatches: u64,
    pub links: u64,
    pub flushes: u64,
    /// Returns to the dispatcher by reason: link requests, indirect-table misses/exits.
    pub exit_link: u64,
    pub exit_dispatch: u64,
    /// Time spent translating (ns).
    pub compile_ns: u64,
    /// Blocks indexed as spanning more than WIDE_PAGES guest pages so far (cumulative: dropped
    /// ones are not subtracted; such blocks are checked on every invalidation).
    pub wide_blocks: u64,
    /// Inline caches (`Config::ic_calls`, `ic_jumps`) filled with a target, and given up
    /// (their target was no translated block: ARM64EC code, an exit), [`ic`].
    pub ic_fills: u64,
    pub ic_off: u64,
    /// Blocks translated by the dispatcher (not loaded from the persistent cache or staged by
    /// [`ahead`]).
    pub compiled: u64,
    /// Code-cache bytes skipped to align blocks (`Config::align`).
    pub align_pad: u64,
    /// XPERF-CC128: bytes for blocks in the current code cache, in use there, the most in use
    /// in any cache so far, and caches replaced because one filled (a full retranslation each).
    pub cache_size: u64,
    pub cache_used: u64,
    pub cache_peak: u64,
    pub cache_replaced: u64,
}

/// Host register of each guest GPR (RAX..R15): the ARM64EC mapping (`btcpu::EC_GPR`), except
/// RSP, which lives in x15 (sp itself stays the host stack until a native call). Entering
/// ARM64EC code is then `mov sp, x15` with no register shuffling.
pub(crate) const GP: [R; 16] = [8, 0, 1, 27, 15, 29, 25, 26, 2, 3, 4, 5, 19, 20, 21, 22];
/// `CpuState*`, JIT data and the return ring live in x28/x23/x24: callee-saved for helpers and
/// never used by ARM64EC code, so they survive native calls.
pub(crate) const ST: R = 28;
pub(crate) const TBL: R = 23;
pub(crate) const RING: R = 24;
/// Lazy flags (spilled around helpers; live across guest calls and returns in 32-bit code and,
/// under Config::x64_flags_calls, in x64 code).
pub(crate) const FOP: R = 13;
pub(crate) const FRES: R = 14;
pub(crate) const FS1: R = 6;
pub(crate) const FS2: R = 7;
/// Scratch registers of generated code and stubs (caller-saved).
pub(crate) const T0: R = 9;
pub(crate) const T1: R = 10;

/// JIT data area layout (pointed to by x23, `TBL`).
pub(crate) mod data {
    pub const F32_DNAN: u32 = 0;
    pub const F32_QBIT: u32 = 16;
    pub const F64_DNAN: u32 = 32;
    pub const F64_QBIT: u32 = 48;
    /// PMOVMSKB: byte k holds 1 << (k % 8).
    pub const PMOVMSK: u32 = 64;
    /// ARM64EC code bitmap (one bit per 4 KiB page), 0 when there is none.
    pub const EC_MAP: u32 = 80;
    /// Address of an x64 `ret` outside EC code (0: none), the return address of entry thunks
    /// entered with a misaligned x64 stack (`ec_call`).
    pub const X64_RET: u32 = 88;
    /// Process-wide host addresses generated code loads (`ldr [x23, #slot]`) instead of
    /// holding them as immediates, so a block's code is the same in every process (the
    /// persistent translated-code cache, x86-emulator.md 10.10): [`HostSlot`] * 8 from here.
    pub const HOST: u32 = 96;
    /// Indirect-branch table: 16-byte `(guest, host)` entries at [`super::table_hash`], read
    /// and written as whole pairs (LDP/STP; FEAT_LSE2). An empty slot's key never matches a
    /// lookup there ([`super::table_empty_key`]: slot 0 holds 1), so a null target misses.
    /// (At 272 since HostSlot::HitIndex, OCTANE-JIT 2.1 part 2: 16-byte aligned, and within the
    /// LDP/STP offset's reach of 504.)
    pub const TABLE: u32 = 272;
    /// 256 K direct-mapped entries (4 MiB, zero pages until touched): SQLite's indirect calls
    /// and returns ping-ponged in 4 K (592 k dispatcher round trips per run), and Octane's
    /// 463 k live blocks conflicted in 64 K (OCTANE-JIT 2.1). The generated code's
    /// mask and the stubs' follow it (same words).
    pub const TABLE_BITS: u32 = 18;
    /// A thread's return-address ring (x29, [`super::JitThread`]): 64 KiB aligned to its size.
    pub const RING_SIZE: usize = 1 << 16;
    /// Tier 2's function counters (Config::tier2_func, docs/designs/x86-t2-func.md §8.2):
    /// [`T2F_SLOTS`] i32 countdowns after the table, reached as `add x16, x23, #0x401, lsl #12`
    /// plus the slot's offset (no load). Plain loads and stores: a lost decrement only delays
    /// an ask.
    pub const T2F: u32 = 0x401 << 12;
    pub const T2F_SLOTS: u32 = 4096;
    /// J4 IC-CALLINL per-site leaky-bucket miss debt (`Config::ic_callinl_deopt`):
    /// [`IC_DEOPT_SLOTS`] u32 debt slots after `T2F`, reached as `add x17, x23, #0x405, lsl #12`
    /// plus `4 * slot` (starts at 0; +16 per miss, -1 per hit down to 0, deopt at >= 16 * N;
    /// plain 32-bit loads/stores, no flags touched, no process-wide atomic).
    pub const IC_DEOPT: u32 = 0x405 << 12;
    pub const IC_DEOPT_SLOTS: u32 = 4096;
    pub const SIZE: usize = IC_DEOPT as usize + 4 * IC_DEOPT_SLOTS as usize;
}

const _: () = assert!(data::T2F as usize >= data::TABLE as usize + (16 << data::TABLE_BITS));
pub use data::IC_DEOPT_SLOTS;

const _: () = assert!(data::IC_DEOPT as usize >= data::T2F as usize + 4 * data::T2F_SLOTS as usize);
const _: () = assert!(data::IC_DEOPT & 0xfff == 0 && (data::IC_DEOPT >> 12) <= 0xfff);

/// A block's link slots: (byte offset, guest target, BL) ([`translate::Out::slots`]).
type Slots = Vec<(u32, u64, bool)>;

/// What a live_in memo was computed from: its reads and their bytes ([`Jit::read_note`]).
type MemoReads = (Vec<(u64, u32)>, Vec<u8>);

/// Instructions in a thread's single-step scratch block (`Jit::compile_single`).
const SCRATCH_WORDS: usize = 1024 - SCRATCH_STUB;
/// Words behind it for a misaligned access ([`step_scratch_stub`]); 4 KiB with the block.
const SCRATCH_STUB: usize = 3;

/// [`HostSlot`] and its `COUNT` from one list, so a slot cannot be added without being
/// counted (`data::HOST + 8 * COUNT <= data::TABLE`, asserted below).
macro_rules! host_slots {
    ($($(#[$doc:meta])* $slot:ident,)+) => {
        /// The data area's host-address slots ([`data::HOST`]).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u32)]
        pub(crate) enum HostSlot {
            $($(#[$doc])* $slot,)+
        }

        impl HostSlot {
            pub(crate) const COUNT: u32 = [$(HostSlot::$slot),+].len() as u32;
        }
    };
}

host_slots! {
    Interp,
    Cond,
    Materialize,
    SaveCf,
    TraceBlock,
    /// HeapT0's size classes and span map (filled when the host registers HeapT0)
    HeapClasses,
    HeapSpanmap,
    /// HeapT0's generation words (heap 0's; `HeapT0::gens`)
    HeapGens,
    /// The x87 transcendentals' constants (`crate::x87::trig::K`)
    X87Trig,
    /// `translate::X87_SCREEN_ROLLBACKS` (counted by the rollback stubs)
    X87ScreenRollbacks,
    /// `translate::X87_SCREEN_SKIPS` (counted by the entry skip stubs)
    X87ScreenSkips,
    /// The current cache's `ec_call` stub (an indirect-table entry's host for ARM64EC code:
    /// inline caches never ask to be filled with such a target, jit/ic.rs)
    EcCall,
    /// `translate::X87_F64_ROLLBACKS` (counted by the double runs' rollback stubs)
    X87F64Rollbacks,
    /// `translate::X87_F64_SKIPS` (counted by the double runs' entry skip stubs)
    X87F64Skips,
    /// [`spinwait::helper_spinwait`] (SPIN-THREADS, `Config::spinwait`)
    SpinWait,
    /// `translate::X87_PC64_ENTRIES` (debug builds: the 64-bit variants' first passes entered)
    X87Pc64Entries,
    /// `translate::X87_RANGE_ENTRIES` (debug builds: `Config::x87_range`'s variants entered)
    X87RangeEntries,
    /// `translate::X87_NEON_SIDE_EXITS` (debug builds: `Config::x87_neon`'s side exits taken)
    X87NeonSideExits,
    /// `translate::X87_NEON_ZONE_ENTRIES` (debug builds: `Config::x87_neon_zone`'s certified
    /// passes entered under the guest's FPCR)
    X87NeonZoneEntries,
    /// `translate::X87_STATIC_FORWARD_DEOPTS` (counted by `Config::x87_static`'s forward
    /// deoptimization stubs)
    X87StaticForwardDeopts,
    /// [`Config::lockfree_hits`]: this Jit's hit index's first set ([`hitindex::HitIndex::base`],
    /// its (generation, multiplier) pair 16 bytes below), which the shared indirect stub probes
    /// under [`Config::ind_probe`]; 0 without the index.
    HitIndex,
}

impl HostSlot {
    /// x64 processes: the x64 heap binding's table ([`native::X64_HEAP_TABLE`], filled by
    /// [`Jit::x64_heap_slots`]). HeapT0 is i386's alone, so its first slot serves (the data
    /// area has no free slot: KEYGEN follows the last).
    pub(crate) const X64_HEAP: HostSlot = HostSlot::HeapClasses;
    pub(crate) fn off(self) -> u32 {
        data::HOST + 8 * self as u32
    }
}

const _: () = assert!(data::HOST + 8 * HostSlot::COUNT <= data::TABLE);
const _: () = assert!(data::TABLE.is_multiple_of(16) && data::TABLE <= 504);

/// Exit reasons in x17 / the trampoline's return value (low 2 bits).
pub(crate) const EXIT_DISPATCH: u64 = 0;
pub(crate) const EXIT_LINK: u64 = 1;
pub(crate) const EXIT_FAULT: u64 = 2;
/// A single-step block's entry safe point (a request pending): its instruction did not run.
pub(crate) const EXIT_SAFE: u64 = 3;
/// Dead-entry flag markers in `X17` / the trampoline's return value: when set,
/// [`clean_exit_flags`] resets `cpu.flags.op = MATERIALIZED` in Rust right after `enter()`
/// returns, before any observer (`SAFE_POINT`, `CROSS_POINT`, `FlagState::to_nzcv`,
/// interpreter, etc.) reads `cpu.flags`. Folded into the existing `X17` immediate at zero
/// code-size cost: bit 63 for `EXIT_LINK` (`orr_imm` over the slot pointer), bit 15 for
/// `EXIT_DISPATCH`/`EXIT_FAULT`/`EXIT_SAFE` (whose unmarked codes fit in bits 0..14).
pub(crate) const EXIT_LINK_DEAD: u64 = 1 << 63;
pub(crate) const EXIT_CODE_DEAD: u64 = 1 << 15;
/// An `EXIT_FAULT` code that is no fault: a store dropped the running block's own translation
/// (fault.rs `smc_fault`); the run loop executes the instruction at `rip` alone, then goes on.
pub(crate) const SMC_STEP: u64 = 0xfff;
/// Another such code: the interpreter helper's instruction wrote to translated code (maybe
/// its own block's) and completed; the run loop goes on at `CpuState::fault_addr`, the
/// instruction after it.
pub(crate) const SMC_RESUME: u64 = 0xffe;
/// Another such code: the instruction at `rip` must run in the interpreter (its generated code
/// trapped on a denormal input under MXCSR.FTZ alone, fault.rs `try_fp_trap`, or an LDMXCSR
/// left DAZ alone: [`fpcr_stub`]); nothing of it ran. The run loop interprets it, then goes on.
pub(crate) const FP_STEP: u64 = 0xffd;
/// Another such code: the block's entry check (`Config::given_up_checks`) found its guest
/// bytes changed; nothing of it ran. The run loop drops it and looks `rip` up again.
pub(crate) const SMC_STALE: u64 = 0xffc;
/// Another such code: a CLFLUSH/CLFLUSHOPT ran in the helper on a line of a given-up page
/// ([`FLUSH_LINE`]); the run loop drops that line's translations and goes on at the next
/// instruction (in fault_addr).
pub(crate) const SMC_FLUSH: u64 = 0xffb;
/// Another such code: the interpreter helper's instruction completed and left the thread in a
/// state only the interpreter runs (`Config::fp_exceptions`, [`crate::fpx::interp_now_on`]: a
/// class unmasked in MXCSR or an x87 exception pending, after FXRSTOR, XRSTOR, FLDENV, FRSTOR
/// or an x87 slow path); the run loop goes on at `CpuState::fault_addr`, the instruction
/// after it, and interprets from there.
pub(crate) const FP_MODE: u64 = 0xffa;
/// Another such code: a function entry's counter ran out (Config::tier2_func, tier2/mod.rs
/// `Jit::t2_func_wants`); nothing of the block ran. The run loop asks tier 2 for the head at
/// `rip`, which re-arms the counter or patches it out, and goes on there.
pub(crate) const T2F_ASK: u64 = 0xff9;
/// Another such code: a return reached the resume stub of a function profile's call-out
/// (Config::t2func_callout, tier2/func.rs: the stub is the host side of the ring entry the
/// profile pushed for the CALL it let tier 1 make); `rip` is the return address. The run loop
/// resumes that invocation's profile when the thread has it suspended at `rip` with RSP in its
/// frame, else drops it, and goes on at `rip`.
pub(crate) const T2F_RESUME: u64 = 0xff8;
/// Another such code: a guarded inlined `CallInd` site's leaky-bucket miss debt hit its threshold
/// (`Config::ic_callinl_deopt`). The slot index is in bits 16..32 of the
/// exit word (`(slot << 16) | [EXIT_CODE_DEAD] | (IC_DEOPT << 2) | EXIT_FAULT`); `rip` is the
/// missed callee target with the return address already pushed on the guest stack. Bit 15
/// (`EXIT_CODE_DEAD`) sits cleanly between `(IC_DEOPT << 2) | EXIT_FAULT` (`0x3fde < 0x8000`) and
/// the slot (`>= 1 << 16`) and is stripped by `clean_exit_flags`. The run loop drops and
/// recompiles the caller block with that site refused for future inlining, then dispatches `rip`.
pub(crate) const IC_DEOPT: u64 = 0xff7;
const _: () = assert!((IC_DEOPT << 2) < EXIT_CODE_DEAD && EXIT_CODE_DEAD < (1 << 16));
/// [`Config::t2func_hot`]'s and [`Config::t2func_k`]'s defaults.
pub const T2FUNC_HOT_DEFAULT: u32 = 4096;
pub const T2FUNC_K_DEFAULT: u32 = 16;
/// Interpreter-helper instructions that left generated code for the interpreter ([`FP_MODE`]).
pub static FP_MODE_EXITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [`test_hw_enables`]'s value (u32::MAX: none).
static HW_ENABLES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// The trap enables of the hardware path (`Config::fp_exceptions` on, [`crate::fpx::Mode::Hw`])
/// this host keeps: FPCR.IOE, DZE and OFE as [`crate::fpx::host_enables`] finds them, or the
/// value [`test_hw_enables`] set. Jits built with the switch on arm them in [`fpcr_stub`], and
/// the run loop runs generated code in that mode.
pub fn hw_enables() -> u32 {
    #[cfg(feature = "test-hooks")]
    HW_ENABLES_READS.with(|n| n.set(n.get() + 1));
    let v = HW_ENABLES.load(std::sync::atomic::Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    crate::fpx::host_enables()
        & (crate::fpx::FPCR_IOE | crate::fpx::FPCR_DZE | crate::fpx::FPCR_OFE)
}

/// Tests: [`hw_enables`] reports `v` (None: the host's) from now on, for the Jits built after
/// and for the run loop. Where the host has no such enable its write is ignored, nothing traps,
/// and generated code computes the masked result.
#[doc(hidden)]
pub fn test_hw_enables(v: Option<u32>) {
    HW_ENABLES.store(v.unwrap_or(u32::MAX), std::sync::atomic::Ordering::Relaxed);
}
#[cfg(feature = "test-hooks")]
thread_local! {
    static HW_ENABLES_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Tests: how often this thread asked [`hw_enables`] (with the switch off the run loop never
/// does, so no process without it probes the host's enables).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn test_hw_enables_reads() -> u64 {
    HW_ENABLES_READS.with(|n| n.get())
}
/// Lines dropped by CLFLUSH/CLFLUSHOPT in given-up pages ([`SMC_FLUSH`]).
pub static FLUSHED_LINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
thread_local! {
    /// The line of this thread's last [`SMC_FLUSH`] exit (0: none).
    pub(crate) static FLUSH_LINE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
/// Stale exits in a row at one address before its instruction is interpreted
/// ([`JitThread::stale_block`]).
const STALE_STEP: u32 = 4;
/// After a foreign step ([`smc::FOREIGN_STEPS`]): instructions run on in the interpreter while
/// they stay in that host page. Each round of a looping writer costs a thread STALE_STEP
/// retranslations; this many interpreted instructions per round keep the code caches those use
/// to about one 64 MiB cache per 10^9 instructions on a page written without pause, and bound
/// how long a thread interprets a hot page after its writer stopped (well under a second).
const FOREIGN_BURST: u32 = 1 << 16;
/// Blocks of given-up pages that found their bytes changed at entry ([`SMC_STALE`]).
pub static GIVEN_UP_STALE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Stale blocks logged under [`Config::check_every_block`] (the first of the process).
const STALE_LOG: u64 = 64;
/// Translations refused at publish because a page of theirs was given up while they were made
/// without the entry check (translated again with it).
pub static GIVEN_UP_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Instructions run in the interpreter because MXCSR had DAZ without FTZ ([`fpcr_stub`]), or
/// an FP exception was unmasked or pending under Config::fp_exceptions ([`fp_stats_line`]).
pub static DAZ_STEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Interpreter-helper instructions that wrote to translated code and left their block
/// ([`SMC_RESUME`]).
pub static SMC_RESUMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn fault_code(f: Fault) -> u64 {
    match f {
        Fault::InvalidOpcode => 1,
        Fault::DivideError => 2,
        Fault::Breakpoint => 3,
        Fault::GeneralProtection => 4,
        Fault::Syscall => 5,
        Fault::PageFault => 6,
        Fault::SingleStep => 7,
        Fault::Overflow => 8,
        Fault::BoundRange => 9,
        Fault::SimdFp => 10,
        Fault::X87Fp => 11,
        Fault::SoftInt(n) => 0x100 | n as u64,
    }
}

fn fault_from(code: u64) -> Fault {
    match code {
        1 => Fault::InvalidOpcode,
        2 => Fault::DivideError,
        3 => Fault::Breakpoint,
        5 => Fault::Syscall,
        6 => Fault::PageFault,
        7 => Fault::SingleStep,
        8 => Fault::Overflow,
        9 => Fault::BoundRange,
        10 => Fault::SimdFp,
        11 => Fault::X87Fp,
        c if c & 0x100 != 0 => Fault::SoftInt(c as u8),
        _ => Fault::GeneralProtection,
    }
}

/// An instruction executed by the interpreter helper from generated code.
pub(crate) struct HInst {
    pub addr: u64,
    pub inst: Inst,
}

/// Reclaimed caches' helper-instruction arenas and guest maps, dropped after the translation
/// lock is released and before `lock_leave` re-enables suspend/exit signals.
struct DroppedHarena {
    #[allow(
        clippy::vec_box,
        reason = "generated code holds pointers to the HInsts, so each must stay at a fixed address"
    )]
    _harena: Vec<Box<HInst>>,
    _dead: Dead,
    _pruned: Dead,
}

/// A code cache no block is in any more, kept mapped while a thread may still run in it
/// ([`Config::cache_reclaim`]): retired when the epoch moved to `epoch`.
struct Retired {
    cache: CodeCache,
    /// Helper instructions embedded in `cache`'s code; freed when `cache` is reclaimed.
    #[allow(
        clippy::vec_box,
        reason = "generated code holds pointers to the HInsts, so each must stay at a fixed address"
    )]
    harena: Vec<Box<HInst>>,
    /// Guest maps (`bounds` and `statemap` records) for blocks in `cache`, kept while `cache`
    /// stays mapped so a fault in any pinned retired cache reports exact state.
    dead: Dead,
    epoch: u64,
    /// Its ARM64EC table entries were emptied once every thread was past `epoch`, which then
    /// moved: it goes at the next quiescence ([`Jit::reclaim`]).
    vacated: bool,
}

/// [`Config::cache_reclaim`]: one thread's view, for [`Jit::reclaim`] (see
/// docs/designs/x86-cache-churn.md "Reclaim, take 2").
pub(crate) struct Quiet {
    /// While its thread is inside [`JitThread::run`], the epoch its return ring was last reset
    /// at (no prediction into a cache retired later); [`QUIET_OUT`] outside, [`QUIET_IDLE`]
    /// while the run loop waits in a host callback (a suspension's safe point).
    epoch: std::sync::atomic::AtomicU64,
    /// The run's state while `epoch` is not [`QUIET_OUT`] (null for a test's hold): its
    /// `pending` byte 1 is clear while generated code is in an inline call to native code,
    /// which returns through its `resume` stub. Read inside [`QUIET_READERS`].
    cpu: std::sync::atomic::AtomicPtr<crate::CpuState>,
    /// The thread's return ring, which the reclaimer empties for a thread out of generated
    /// code; 0 once its JitThread is gone. Read inside [`QUIET_READERS`].
    ring: std::sync::atomic::AtomicUsize,
    /// The lowest epoch of the outer runs a nested run left live under it (one in generated
    /// code that called a host helper, or in a resumable inline native call): they come back
    /// into caches retired after it; [`QUIET_OUT`] with none.
    floor: std::sync::atomic::AtomicU64,
}

/// [`Quiet::epoch`] of a thread outside generated code.
const QUIET_OUT: u64 = u64::MAX;
/// [`Quiet::epoch`] of a run loop in a host callback: no generated code runs on the thread
/// until it stores its ring epoch again and fences ([`idle_while`]).
const QUIET_IDLE: u64 = u64::MAX - 1;

/// Reclaimers reading a [`Quiet`]'s state and ring: a thread waits for none before its state
/// or ring may go away ([`QuietRun`]'s drop, `Drop for JitThread`).
static QUIET_READERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn wait_quiet_readers() {
    while QUIET_READERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        std::hint::spin_loop();
    }
}

impl Quiet {
    /// The thread's ring was reset at `epoch` (under the lock).
    fn raise(&self, epoch: u64) {
        self.epoch.store(epoch, std::sync::atomic::Ordering::SeqCst);
    }

    /// Read by [`Jit::reclaim`] inside [`QUIET_READERS`]: is the thread out of generated code
    /// (`Some`), and where it will come back into it: the resume stub of an inline native call
    /// and the state it was read from (`Some(Some((resume, cpu)))`), or a lookup (`Some(None)`:
    /// outside the run, or idle in it)? None: it may be running generated code.
    fn resting(&self) -> Option<Option<(usize, *mut crate::CpuState)>> {
        use std::sync::atomic::Ordering;
        let e = self.epoch.load(Ordering::SeqCst);
        if e == QUIET_OUT || e == QUIET_IDLE {
            return Some(None);
        }
        let c = self.cpu.load(Ordering::SeqCst);
        if c.is_null() {
            return None;
        }
        // SAFETY: a state its thread keeps alive while `cpu` points at it and a reader may
        // hold it (QuietRun's drop, Drop for JitThread); byte 1 of `pending` and `resume` are
        // single-copy atomic accesses. ec_call orders its `resume` store before the byte.
        // (Deliberately racy under Rust's model: the run loop and the stubs write these
        // fields plainly through the state; on aarch64 an aligned byte or doubleword access is
        // single-copy atomic, and the stubs' own barriers order them.)
        unsafe {
            let b =
                std::sync::atomic::AtomicU8::from_ptr((&raw mut (*c).pending).cast::<u8>().add(1));
            if b.load(Ordering::SeqCst) != 0 {
                return None;
            }
            let r = std::sync::atomic::AtomicU64::from_ptr(&raw mut (*c).resume);
            Some(Some((r.load(Ordering::Acquire) as usize, c)))
        }
    }
}

/// [`JitThread::run`]'s stay in the emulator, for [`Quiet`]: entered at the thread's ring
/// epoch; left as the outer run's value, or [`QUIET_OUT`] when there is none. No depth count:
/// a run whose host frames were abandoned (continuation style: the engine enters every run at
/// the top of its emulator stack, so a callback from an inline native call, an EC tail jump or
/// a context switch leaves the run under it for good) never drops its guard, and a count kept
/// the next runs from storing their epoch for the rest of the thread.
struct QuietRun {
    q: *const Quiet,
    cpu: *mut crate::CpuState,
    /// The value this run's exit restores, and the state the outer run read.
    prev: (u64, *mut crate::CpuState),
    /// [`Quiet::floor`] as this run's exit restores it.
    prev_floor: u64,
    /// `pending` byte 1, when this run set it.
    set: bool,
}

impl QuietRun {
    fn enter(q: *const Quiet, epoch: u64, cpu: *mut crate::CpuState) -> Self {
        use std::sync::atomic::{Ordering, fence};
        // SAFETY: the JitThread holds the Arc for the whole run.
        let r = unsafe { &*q };
        let mut prev = (
            r.epoch.load(Ordering::Relaxed),
            r.cpu.load(Ordering::Relaxed),
        );
        let mut prev_floor = r.floor.load(Ordering::Relaxed);
        debug_assert!(
            prev.1.is_null() || prev.1 == cpu,
            "nested JitThread::run on a distinct CpuState"
        );
        // SAFETY: the run's own state.
        let c = unsafe { &mut *cpu };
        // An outer run that is in neither generated code (host_sp) nor a resumable inline
        // native call (saved_sp) was abandoned (and so were the runs under it), or waits in a
        // host callback at its run loop (QUIET_IDLE), which stores its epoch again when the
        // callback returns (idle_while) and keeps the floor of any live run under it
        if prev.0 != QUIET_OUT && c.host_sp == 0 && c.saved_sp == 0 {
            if prev.0 != QUIET_IDLE {
                prev_floor = QUIET_OUT;
                r.floor.store(QUIET_OUT, Ordering::SeqCst);
            }
            prev = (QUIET_OUT, std::ptr::null_mut());
        } else if prev.0 < QUIET_IDLE {
            // a live outer run comes back into the caches retired after its epoch, which this
            // run's own epoch no longer covers (before the epoch: a reclaimer that reads this
            // run's epoch reads the floor after it)
            r.floor.store(prev_floor.min(prev.0), Ordering::SeqCst);
        }
        // "in the emulator" for the run (xtajit sets it for its whole run itself): clear only
        // while generated code is in an inline native call (ec_call, resume)
        let set = c.pending_byte(1) == 0;
        if set {
            c.set_pending_byte(1, 1);
        }
        r.cpu.store(cpu, Ordering::SeqCst);
        // (before the published epoch is read: Jit::reclaim sees this store, or this
        // thread sees the epoch a retirement moved and takes the lock, which resets its ring)
        r.epoch.store(epoch, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        QuietRun {
            q,
            cpu,
            prev,
            prev_floor,
            set,
        }
    }
}

impl Drop for QuietRun {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        // SAFETY: as in enter.
        let r = unsafe { &*self.q };
        // (after every access of this run to generated code)
        r.epoch.store(self.prev.0, Ordering::SeqCst);
        if r.floor.load(Ordering::Relaxed) != self.prev_floor {
            // (a reclaimer that read this run's epoch reads the floor after it)
            wait_quiet_readers();
            r.floor.store(self.prev_floor, Ordering::SeqCst);
        }
        if self.prev.1 != self.cpu {
            r.cpu.store(self.prev.1, Ordering::SeqCst);
            // (no reclaimer reads this run's state once this returns)
            wait_quiet_readers();
        }
        if self.set {
            // SAFETY: the run's own state, alive for the run; release orders any ring writes
            // of a nested run before byte 1 reads clear to a reclaimer.
            unsafe {
                std::sync::atomic::AtomicU8::from_ptr(
                    (&raw mut (*self.cpu).pending).cast::<u8>().add(1),
                )
                .store(0, Ordering::Release);
            }
        }
    }
}

/// [`Config::cache_reclaim`]: `f`, a host callback at the run loop (a suspension's safe point,
/// cross-process work), with the thread shown as out of generated code ([`QUIET_IDLE`]), so a
/// thread suspended there keeps no retired cache. The ring epoch and state are stored again and
/// fenced before the loop looks up any code, as at a run's entry (a nested run in the callback
/// left them as it found no outer run in generated code: [`QuietRun::enter`]).
fn idle_while<T>(
    q: Option<&Quiet>,
    epoch: u64,
    cpu: *mut crate::CpuState,
    f: impl FnOnce() -> T,
) -> T {
    use std::sync::atomic::{Ordering, fence};
    let Some(q) = q else { return f() };
    q.epoch.store(QUIET_IDLE, Ordering::SeqCst);
    let v = f();
    q.cpu.store(cpu, Ordering::SeqCst);
    q.epoch.store(epoch, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    v
}

/// An older live code cache ([`Config::cache_units`]): its blocks branch to its own stubs.
struct Unit {
    cache: CodeCache,
    stub_bytes: usize,
    /// Helper instructions embedded in `cache`'s code; moves to `Retired` on eviction.
    #[allow(
        clippy::vec_box,
        reason = "generated code holds pointers to the HInsts, so each must stay at a fixed address"
    )]
    harena: Vec<Box<HInst>>,
}

/// Addresses of the shared stubs at the start of the code cache.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stubs {
    pub enter: usize,
    pub exit: usize,
    pub helper: usize,
    /// As `helper`, for instructions that read or raise MXCSR flags: those accumulated in
    /// FPSR are stored to the state first (reading FPSR costs ~5 ns).
    pub helper_fp: usize,
    pub indirect: usize,
    /// Tail of `exit` after the spill: restores the enter frame and returns x0.
    pub epilogue: usize,
    /// x16 = an ARM64EC function, its x64 return address at [RSP]: call it through its entry
    /// thunk (exit to the dispatcher when it has none).
    pub ec_call: usize,
    /// Back from native code (`RetToEntryThunk`): x28 = state, x30 = guest RIP, sp = RSP.
    pub resume: usize,
    /// T1 native call (native.rs): x16 = function, x17 = context; returns T0 = code, T1 =
    /// value with the guest state reloaded.
    pub ncall: usize,
    /// Where a host fault in a T1 function resumes (sp = `CpuState::saved_sp`): a decline.
    pub ncall_landing: usize,
    /// The leaf variant of `ncall` (native.rs `NativeBind::leaf`) and its landing pad.
    pub ncall_leaf: usize,
    pub ncall_leaf_landing: usize,
    /// w16 = MXCSR: FPCR = MXCSR's controls ([`fpcr_stub`]); x16/x17 clobbered, RET to x30.
    pub fpcr: usize,
    /// Dynamic NZCV-CARRIER conversion for 32/64-bit SAR/ADD/SHL/DEC/INC/SHR
    /// ([`translate::carrier_dyn_stub`]): w17 = kind, returns w17 = 1 (handled) or 0 (fallback),
    /// RET to x30.
    pub carrier_dyn: usize,
    /// OPT-X64 SAVECF_STUB (`translate::save_cf_stub`): register-only CF save into
    /// `[ST + off::RFLAGS]` for any lazy-flags producer kind at 1/2/4/8-byte width. Clobbers
    /// X16, X17, T2, AD, NZCV, and X30; never touches guest GPRs or vector registers.
    pub save_cf: usize,
    /// `Config::stub_mat`: pure-ARM64 lazy-flag materializer (falls through to
    /// `helper` for unhandled kinds or when `HELPER_PROFILE` is active).
    pub materialize: usize,
    /// The trap enables [`fpcr_stub`] arms for unmasked classes ([`hw_enables`] with
    /// `Config::fp_exceptions` on, else 0); translated x87 zones switch FPCR for them too.
    pub hw: u32,
}

/// Stub ids (the persistent cache stores stub branches by id).
pub(crate) const NSTUBS: usize = 16;

impl Stubs {
    /// The stubs in stub-id order.
    pub(crate) fn list(&self) -> [usize; NSTUBS] {
        [
            self.enter,
            self.exit,
            self.helper,
            self.helper_fp,
            self.indirect,
            self.epilogue,
            self.ec_call,
            self.resume,
            self.ncall,
            self.ncall_landing,
            self.ncall_leaf,
            self.ncall_leaf_landing,
            self.fpcr,
            self.carrier_dyn,
            self.save_cf,
            self.materialize,
        ]
    }
}

impl Block {
    /// The block was translated from bytes in `[addr, end)`, or calls a native entry there
    /// directly.
    fn covers(&self, addr: u64, end: u64) -> bool {
        (self.guest_lo < end && self.guest_end > addr)
            || self.ahead.iter().any(|&(lo, hi)| lo < end && hi > addr)
            || self.deps.iter().any(|&d| {
                // the entry window (i386 NativeBind [-5, +11) and x64-heap [-8, +16))
                let lo = d.saturating_sub(native::DEP_PRE);
                let hi = d.saturating_add(native::DEP_POST);
                lo < end && hi > addr
            })
    }
}

struct Block {
    host: usize,
    /// Guest bytes the translation was made from: [guest_lo, guest_end).
    guest_lo: u64,
    guest_end: u64,
    /// Patched link slots jumping here: (slot address, original instruction word).
    incoming: Vec<(usize, u32)>,
    host_len: usize,
    /// Instruction boundaries (host offset, guest address) for fault mapping.
    bounds: Vec<(u32, u64)>,
    /// `Config::statemap` (translate::Out::states): (index into `bounds`, record), sparse and
    /// sorted.
    states: Vec<(u32, statemap::InsnState)>,
    /// Bound native entries called directly (translate::Out::deps).
    deps: Vec<u64>,
    /// Hash of the guest bytes it was translated from (translate::Out::hash).
    hash: u64,
    /// `Config::x87_zone_links` (translate::Out::zone_entry, zone_x); None without either.
    zone: Option<Box<ZoneLinks>>,
    /// `Config::bcond_exact` (translate::Out::bcond_slots): `(slot_off, bcond_off)` byte offsets
    /// for conditional exits whose `B.cond` targets the slot directly.
    bcond_slots: Box<[(u32, u32)]>,
    /// `Config::call_cont` (translate::Out::conts): (continuation NOP, its exit) byte offsets,
    /// patched when the block is dropped.
    conts: Box<[(u32, u32)]>,
    /// `Config::ic_calls`, `ic_jumps` (translate::Out::ics): (link slot, literal) byte offsets
    /// of the block's inline caches ([`ic`]).
    ics: Box<[(u32, u32)]>,
    /// `Config::ic_miss_trim` (translate::Out::ic_skips): `(slot_off, skip_off)` byte offsets of
    /// the single-word `b chk` patched to `NOP` on fill or OFF.
    ic_skips: Box<[(u32, u32)]>,
    /// translate::Out::loops: a back edge to its own entry inside its code.
    loops: bool,
    /// `Config::leaf_poll` (translate::Out::pure_ret_leaf): strictly straight-line block with
    /// zero outgoing branches/calls/loops whose sole terminator is `Op::Ret`.
    pure_ret_leaf: bool,
    /// Guest bytes outside [guest_lo, guest_end) that live_in's look-ahead decoded to decide the
    /// flags it keeps at its exits ([lo, hi) runs: a callee's or a jump target's first
    /// instructions): a change there drops it too, or a flag store it skipped would stay skipped
    /// after the code it looked at was rewritten.
    ahead: Box<[(u64, u64)]>,
    /// A function unit (translate::Out::unit, [`unitrt`]): its span covers every range it
    /// holds, it is never parked, and dropping it kicks the running threads.
    unit: bool,
    /// A tier-1 multi-path region (translate::Out::region: at least one fork, or a unit).
    region: bool,
    /// Loaded from the persistent cache while a tier-3 switch is on, or a miss's translation
    /// under [`Jit::unit_hot`]: canonical code, translated again with the live Config (a unit
    /// where one forms) once it is hot ([`unitrt`] tier-up).
    canon: bool,
    /// Loaded from the persistent cache (its tier-up counts as `tc_tierup`, else `hot_tierup`).
    cached: bool,
    /// `Config::call_inline_big` (translate::Out::inl_big): the big leaves it holds a copy of
    /// ([`Jit::inl_copies`]).
    inl_big: Box<[u64]>,
    /// Byte offset past `byte_check` when entry flags are dead under [`Config::may_tear`] (0
    /// otherwise): a fault inside `[host, host + dead_check_end)` clears any torn `FOP` before
    /// returning to Rust.
    dead_check_end: u32,
}

/// [`Config::jitapp`]: a block's guest runs (its hashed runs, then its look-ahead runs) and
/// their bytes as it was translated from them, and its body word's offset ([`Jit::revive`]).
struct Keep {
    /// The host start of the block it was made for (a tier-2 region installed at the same
    /// entry is another block).
    host: usize,
    runs: Box<[(u64, u32)]>,
    bytes: Box<[u8]>,
    body: Option<u32>,
    /// Its cause tags (`wall_tags`), kept while it is parked.
    tags: Option<(usize, profile::TagRuns)>,
    /// The block while it is parked (in [`Jit::dormant`]). The room is allocated with the
    /// keep, at publish: a write fault parks a block in its signal handler, which neither
    /// allocates nor frees for the switch.
    parked: Option<Block>,
}

impl Keep {
    /// The guest ranges block `b` (parked with this keep, `bounds` its instruction boundaries)
    /// depends on: its runs, a 16-byte window at each instruction and each native window.
    fn ends<'a>(
        &'a self,
        b: &'a Block,
        bounds: &'a [(u32, u64)],
    ) -> impl Iterator<Item = (u64, u64)> + 'a {
        self.runs
            .iter()
            .map(|&(a, n)| (a, a + u64::from(n)))
            .chain(bounds.iter().map(|&(_, a)| (a, a + 16)))
            .chain(b.deps.iter().map(|&d| {
                (
                    d.saturating_sub(native::DEP_PRE),
                    d.saturating_add(native::DEP_POST),
                )
            }))
    }

    /// Are the guest bytes of every run what the block was translated from? Fault-safe reads.
    fn matches(&self) -> bool {
        let mut at = 0usize;
        let mut buf = [0u8; 256];
        for &(a, n) in self.runs.iter() {
            let mut a = a;
            let mut left = n as usize;
            while left > 0 {
                let k = left.min(buf.len());
                let Some(want) = self.bytes.get(at..at + k) else {
                    return false;
                };
                if !xcopy::copy(&mut buf[..k], a) || buf[..k] != *want {
                    return false;
                }
                at += k;
                a += k as u64;
                left -= k;
            }
        }
        at == self.bytes.len()
    }
}

/// A dropped block's host range, instruction boundaries and their state records
/// ([`Jit::insn_at`]: a guest fault on a thread still running it, XS1).
type Dead = std::collections::BTreeMap<usize, (usize, Vec<(u32, u64)>, StateRecs, u32)>;
/// A block's state records (`Config::statemap`), by bounds index.
type StateRecs = Vec<(u32, statemap::InsnState)>;

/// Express words patched by [`Jit::zone_express`] (`Config::x87_zone_links`): link time only,
/// for tests that must see an x87 zone exit linked past its zone switch.
pub static ZONE_EXPRESS_LINKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A block's x87 zone links (`Config::x87_zone_links`, [`Jit::zone_express`]).
struct ZoneLinks {
    /// (code past the first instruction's zone switch, the stub that checks first), as byte
    /// offsets from the block's start.
    entry: Option<(u32, u32)>,
    /// Exits left in a zone: (express word, link slot, B.cond to the express word) offsets.
    express: Vec<(u32, u32, Option<u32>)>,
}

pub struct Jit {
    cfg: Config,
    cache: CodeCache,
    stubs: Stubs,
    stub_bytes: usize,
    data: *mut u8,
    blocks: AddrMap<Block>,
    /// Which blocks a range of guest code can touch, so that invalidation does not walk every
    /// block (.NET flushes hundreds of times while holding about 230 K blocks: the walks held
    /// the translation lock for most of pwsh's time): guest 4 KiB page -> entries of blocks
    /// whose bytes or entry windows lie there. Blocks spanning more than [`WIDE_PAGES`] pages
    /// (jumps threaded far apart) are in `wide`, checked on every invalidation.
    by_page: AddrMap<Vec<u64>>,
    /// The keys of `by_page` in order: a range wider than the code it may hold (a heap free or
    /// protection change between two modules) finds its code pages without a walk.
    code_pages: std::collections::BTreeSet<u64>,
    wide: AddrSet,
    /// `Config::align`: guest targets of backward exits seen so far (loop heads of loops whose
    /// back edge was translated before the head: a rotated loop entered at its condition).
    loop_targets: AddrSet,
    /// `Config::align`: the cursor the last [`Jit::align_block`] left and the bytes it skipped,
    /// counted in `Stats::align_pad` once a block is pushed there (a refused publish round's
    /// pad is not).
    align_pending: (usize, u64),
    /// Host start of each block -> its entry (host pc -> guest instruction for faults).
    by_host: std::collections::BTreeMap<usize, u64>,
    /// Dropped blocks of the current cache by host start: (host length, bounds). A thread may
    /// still run a dropped translation (it was inside when another thread's write dropped it,
    /// descheduled or looping), and a guest fault there must report its own instruction
    /// (XS1). Host code is never reused within a cache, so the ranges stay valid until the
    /// cache goes.
    dead: Dead,
    exits: AddrSet,
    /// SPIN-THREADS (`Config::spinwait`): poll-loop entries found so far (translations from
    /// elsewhere stop there; the entry's own translation calls the helper), and addresses
    /// found not to be one ([`Jit::spin_head`]).
    pub(crate) spin_heads: std::collections::BTreeSet<u64>,
    /// (by 4 KiB page: a lookup is a hash, a write drops its pages' entries; with their count)
    spin_no: HashMap<u64, AddrSet>,
    spin_no_len: usize,
    /// A staging translator (jit/ahead.rs) whose live Jit tracks writes, so tier 2 can take
    /// its loops: [`Jit::t2_head`] answers as the live one does, though this one has no
    /// smc slot of its own.
    pub(crate) stage_t2: bool,
    /// STAGE-MISS ([`stage`]): its mode (stage::OFF, CANON or LIVE), and whether every miss is
    /// staged (tests) rather than only those that found the lock busy.
    stage_mode: u8,
    stage_always: bool,
    /// Set by the run loop around one lookup: the thread found the lock busy (or always), so a
    /// miss returns [`Step::Stage`] instead of compiling under the lock.
    stage_now: bool,
    /// The miss this thread staged for this lookup: never staged again by it.
    stage_skip: u64,
    /// The record or translation this thread staged for this lookup or link (taken by
    /// [`Jit::stage_take`]).
    stage_ticket: Option<(u64, stage::Staged)>,
    /// Publishing a record made with the live Config: labelled as a compile's block (not
    /// canonical, not cached), so a back edge does not translate it again.
    stage_live_publish: bool,
    /// Publishing a STAGE-MISS record: never the ahead worker's (its map and counters).
    stage_publishing: bool,
    /// [`Config::prelock`]: `(host, slots)` of blocks published as part of a prelock group
    /// (cleared when it exceeds [`prelock::SLOTS_CAP`] or when `epoch` changes).
    prelock_slots: HashMap<u64, (usize, Slots)>,
    /// The `epoch` [`Self::prelock_slots`] belongs to (avoids clearing and freeing `Vec`s in
    /// signal context during `drop_blocks`).
    prelock_slots_epoch: u64,
    /// Misses whose walk found nothing ([`Jit::prelock_wants`]).
    prelock_none: prelock::Memo,
    /// Set around translating/loading a prelock group's entries and its root `X` so
    /// [`Self::publish`] records their `(host, slots)` in [`Self::prelock_slots`].
    prelock_record: bool,
    /// The lowest and one past the highest address in either memo (empty: (MAX, 0)).
    spin_span: (u64, u64),
    /// The exits again, readable without the lock (shared with [`SharedJit`]).
    exit_set: std::sync::Arc<native::ExitSet>,
    /// Guest addresses with a native implementation (H1/H2).
    natives: AddrMap<native::NativeBind>,
    /// Per bound entry: a word holding the host address of the x86 body in the entry's
    /// current translation (0 when there is none); direct call sites continue there after a
    /// decline. Leaked words: call sites keep their addresses for the life of the process.
    bodies: AddrMap<&'static std::sync::atomic::AtomicU64>,
    /// The guest registers at the start of the block being translated (when known): a
    /// `call reg` predicts its target from them (checked at run time, translate::direct_call).
    pub(crate) pred_gpr: Option<[u64; 16]>,
    /// The same for x64 code with `Config::x64_heap`: a `call reg` holding an import's address
    /// (hoisted out of a loop) predicts a HeapAlloc/HeapFree binding ([`translate`]'s
    /// x64_heap_kind), compared at run time.
    pub(crate) pred_gpr64: Option<[u64; 16]>,
    /// Native-code test (ARM64EC code map): guest control reaching such an address exits.
    native: Option<NativeCheck>,
    /// ntdll's `__os_arm64x_check_call` as a C function (vmmate_x64): the ARM64EC target an
    /// x64 sequence stands for (ntdll's x64 syscall stubs -> arm64ec_syscalls[N]), or 0.
    resolver: Option<unsafe extern "C" fn(u64) -> u64>,
    /// Boxed: the current `cache`'s generated code holds pointers to these, so they must not
    /// move; moves into `Unit` or `Retired` with `cache` and is freed when that cache is
    /// reclaimed.
    #[allow(
        clippy::vec_box,
        reason = "generated code holds pointers to the HInsts, so each must stay at a fixed address"
    )]
    harena: Vec<Box<HInst>>,
    live_memo: AddrMap<u64>,
    /// Inline caches whose target had no translation at their last fills, by link slot: how many
    /// fills in a row ([`ic`]; given up at [`ic::TRIES`]).
    ic_tries: AddrMap<u8>,
    /// `Config::ic_callinl`: transient hint set only during `Jit::maybe_ic_inline`'s
    /// one-shot recompile of a hot `CallInd` caller (guarded leaf inline or i386 direct native).
    pub(crate) ic_inl_hint: Option<ic::IcInlHint>,
    /// True when the last successful `publish` actually emitted a guarded IC inline from
    /// `ic_inl_hint` (used by `maybe_ic_inline` to return unused `ic_deopt_meta` slots).
    pub(crate) ic_inl_used: bool,
    /// `Config::ic_callinl`: caller block entries already recompiled once for guarded IC leaf
    /// inlining (prevents recompile storms; cleared on flush/replace_cache and per-block SMC drop).
    ic_inl_tried: HashSet<u64, BuildHasherDefault<AddrHasher>>,
    /// `Config::ic_callinl_deopt`: per-site `call_rip` addresses refused for future guarded IC
    /// leaf inlining after deopting on guard misses (consulted by `maybe_ic_inline`; cleared on
    /// setup-time `flush` and SMC writes overlapping `[call_rip, call_rip + 15)`).
    ic_inl_refused: HashSet<u64, BuildHasherDefault<AddrHasher>>,
    /// `Config::ic_callinl_deopt`: `slot -> (caller_rip, call_rip, block_host)` for per-site
    /// miss countdowns in `data::IC_DEOPT`. Capped at `data::IC_DEOPT_SLOTS` (4096) per `Jit`
    /// lifetime (reset only by setup-time `flush`, never recycled across cache replacements so
    /// retired code and in-flight `IC_DEOPT` exits cannot alias a live slot); once all 4096
    /// slots are assigned, subsequent guarded inlines run with `deopt_slot = None`.
    ic_deopt_meta: Vec<(u64, u64, usize)>,
    /// Slots of `ic_deopt_meta` accounted in [`IC_CALLINL_DEOPT_SLOTS_USED`] (released on
    /// `flush` and `Drop`).
    ic_deopt_slots_accounted: u32,
    /// `Config::call_inline_big`: live blocks holding a copy of each big leaf, by its address
    /// (Block::inl_big; counted at publish and revive, uncounted at drop).
    pub(crate) inl_copies: AddrMap<u16>,
    /// Translations' relocation list, reused (translate::Out::relocs).
    reloc_buf: Vec<(u32, bool, usize)>,
    /// Translations' code buffer, reused ([`Config::xlate_pool`]: translate::Out::code).
    code_buf: Vec<u32>,
    /// [`Config::xlate_pool`]: the translator's working vectors ([`translate::Scratch`]).
    xscr: translate::Scratch,
    /// [`Config::lockfree_hits`]: the second-level index of the blocks in the indirect table
    /// (its entries follow the table's: [`Jit::table_insert`], [`Jit::table_remove`]), read by
    /// threads without the lock; boxed, its address fixed for the Jit's life.
    hits: Option<Box<hitindex::HitIndex>>,
    /// [`Config::xlate_pool`]: publish's runs and their ends, the pages of a block being
    /// (un)indexed ([`Jit::block_pages`]) and the look-ahead runs being merged ([`merge_runs`]).
    pub_runs: Vec<(u64, u64)>,
    pub_ends: Vec<u64>,
    pub_pages: Vec<u64>,
    pages_buf: Vec<u64>,
    merge_buf: Vec<(u64, u64)>,
    /// HeapT0's host slots are filled ([`Jit::heap_slots`]).
    heap_slots_set: bool,
    /// The x64 heap binding's host slots are filled ([`Jit::x64_heap_slots`]).
    x64_heap_set: bool,
    /// While a single-step block is translated: the stepping thread's own interpreter-helper
    /// instruction, reused by every step (no `harena` entry per step).
    pub(crate) step_hinst: *mut Option<Box<HInst>>,
    /// Added to every per-block host value where the translator reads it (`Tr::hv`): nonzero
    /// only for the perturbation check's second translation ([`hostscan`]).
    pub(crate) perturb_salt: u64,
    /// [`tcdry`] (dry run of the persistent cache): the guest bytes the translation decoded,
    /// whether a direct call was predicted from a register, and live_in's runs per memo entry.
    pub(crate) dry_reads: Vec<(u64, u32)>,
    pub(crate) dry_pred: bool,
    /// The translation stopped, or did not thread a jump, at a page not execute-verified yet
    /// (with `track_reads`): a later translation may go further.
    pub(crate) dry_limited: bool,
    /// The guest bytes of each `dry_reads` entry as the translation read them, in order.
    pub(crate) dry_bytes: Vec<u8>,
    /// ARM64EC targets the translation transfers to directly.
    pub(crate) dry_ec: Vec<u64>,
    /// Something the translation read could not be recorded (not cacheable).
    pub(crate) dry_bad: bool,
    /// Guest range live_in's memos were computed from (a change there clears them).
    memo_lo: u64,
    memo_hi: u64,
    /// The guest bytes live_in decoded for the translation in progress ([lo, hi) runs), kept on
    /// its block (Block::ahead); and the runs each memo was computed from.
    ahead: Vec<(u64, u64)>,
    ahead_memo: AddrMap<Box<[(u64, u64)]>>,
    #[cfg(test)]
    live_in_calls: u64,
    #[cfg(test)]
    live_in_misses: u64,
    /// Translations record what they read (`dry_reads`, `dry_pred`): the dry run or the
    /// persistent cache ([`tc`]) is on.
    pub(crate) track_reads: bool,
    /// The persistent translated-code cache is on for this Jit ([`tc::enabled_for`]).
    tc_on: bool,
    /// `Config::region_max`: the PE images regions form in ([`Jit::in_image`]), memoized per
    /// 64 KiB granule and forgotten by the invalidations that unmap them
    /// ([`tc::Images::forget_views`]; the cache's own copy is forgotten only while it is on).
    images: tc::Images,
    /// ... and lookup misses consult it (load or verify mode).
    tc_load: bool,
    /// Verify mode: the cached block the next translation is compared with.
    tc_verify: Option<Box<tc::VerifyCase>>,
    dry_memo: AddrMap<MemoReads>,
    /// Guest range covered by translations (for cheap invalidation checks).
    code_lo: u64,
    code_hi: u64,
    stats: Stats,
    /// Full code caches replaced by a fresh one, and evicted units (threads may still run their
    /// code: kept mapped until [`Jit::reclaim`], if ever).
    retired: Vec<Retired>,
    /// [`Config::cache_reclaim`]: every [`JitThread`]'s [`Quiet`] (one whose thread handle is
    /// gone is dropped at the next reclaim).
    quiet: Vec<std::sync::Arc<Quiet>>,
    /// [`Jit::reclaim`]: the epoch it last looked at and the unlocks to skip until it looks
    /// again at the same one.
    reclaim_seen: (u64, u32),
    /// Reclaimed caches' arenas and guest maps queued during a lock hold
    /// ([`Jit::reclaim_before_alloc`]), freed by [`JitGuard::drop`] after unlocking.
    pending_drop: Vec<DroppedHarena>,
    /// [`Config::cache_units`]: the older live caches, oldest first (the current one is
    /// `cache`); their blocks stay in `blocks`, linked and in the table.
    units: Vec<Unit>,
    /// Veneers by (base of the cache holding the linking slot, target host): one per target
    /// and cache ([`Jit::veneer`]).
    veneers: std::collections::HashMap<(usize, usize), usize>,
    /// Test hook: links go through a veneer even within reach when they cross caches.
    force_veneers: bool,
    /// Translations dropped from the current cache (bytes, blocks) by cause: [`CHURN_FLUSH`]
    /// (flush and protection notifications, [`Jit::invalidate`]), [`CHURN_SMC`] (writes,
    /// [`Jit::invalidate_written`]), [`CHURN_OTHER`]; logged when the cache is replaced and
    /// reset (a cache that fills with dropped code is a churn bug of its own).
    churn: [(u64, u64); 4],
    /// The cause the drops being made now count under (`churn`).
    drop_cause: usize,
    /// The guest entries the cache retired last held, and the translations published into the
    /// current cache at one of them (bytes, blocks): code translated again because a
    /// replacement forgot it, against new code (one game: 56 replacements of 61 MB of live
    /// blocks each). Logged at the next replacement.
    prev_rips: AddrSet,
    again: (u64, u64),
    /// Bumped when translations were dropped or the cache replaced: threads then forget their
    /// predicted returns and links made against older code are not patched.
    epoch: u64,
    /// The SharedJit this Jit lives in (null when used alone): owner of the pages whose writes
    /// [`smc`] tracks for it.
    owner: *const SharedJit,
    /// `owner`'s entry in the smc table's owner registry (None: alone, or the registry was full:
    /// no write tracking).
    smc_id: Option<smc::Owner>,
    /// Owners [`smc::forget`] must not tell to drop code (a write fault dropping it for all of
    /// them right now, or every owner while posted work is drained).
    pub(crate) smc_quiet: u64,
    /// Set while posted work is drained ([`Jit::smc_cross_drain`]): [`smc::forget`] then drops
    /// only this translator's slots and posts nothing.
    smc_drain: bool,
    /// Translated code pages in shared memory and the other views of that memory (double-mapped
    /// code, [`smc::AliasIndex`]).
    pub(crate) alias: smc::AliasIndex,
    /// Blocks dropped by a write fault ([`smc`]): guest rip -> hash of the bytes they came from.
    smc_dropped: AddrMap<u64>,
    /// [`Config::fallsb_churn`]: by host page, the translations at an entry a write dropped
    /// that came back from other bytes (count, [`coverage::TRANSLATED_BLOCKS`] at the last
    /// rewrite, and at this page's last `fallsb_ver` bump).
    pub(crate) fallsb_pages: AddrMap<(u32, u64, u64)>,
    /// ... the host bytes of translations made again at an entry a write dropped, published into
    /// the current cache (the cache's generation: replacements plus flushes, the bytes, and
    /// whether the cache before it was churning: then this one counts as churning too until its
    /// fresh used bytes past `fallsb_prev_live` reach four times the floor, where the quarter
    /// rule can judge it against those fresh bytes), the least that counts ([`FALLSB_FILL_MIN`],
    /// a test hook lowers it), and whether they hold a quarter of it now.
    fallsb_again: (u64, u64, bool),
    /// ... the live host bytes of the cache given up at the last generation change (replacement,
    /// unit eviction, or flush); while carried, [`Self::fallsb_fill_check`] subtracts it (capped
    /// so the carry ends by half the cache) from `cache.used` so retranslating the retired live set neither clears
    /// the carry window nor dilutes the quarter rule.
    fallsb_prev_live: u64,
    fallsb_fill_min: u64,
    pub(crate) fallsb_fill: bool,
    /// ... bumped when a page turns churny, a churny page is rewritten again [`FALLSB_QUIET`] / 2
    /// after its last bump (so a staging translator's copy of a churny page's last rewrite is
    /// never more than that older than the live one), churny pages are dropped at
    /// [`FALLSB_PAGES_MAX`], or `fallsb_fill` changes: a staging translator copies both again
    /// ([`stage::View`]).
    pub(crate) fallsb_ver: u64,
    /// [`Config::stale_scan`]: the bytes of the live blocks.
    pub(crate) stale_book: stalescan::Book,
    /// Set by the translator when the first instruction needs a page [`exec`] has not verified.
    pub(crate) need_verify: Option<u64>,
    /// Translations of the current miss redone because their code changed meanwhile
    /// (`compile_inner`), and whether the next is published without that check.
    smc_retries: u32,
    publish_unchecked: bool,
    /// The retried translation checks its bytes at entry wherever it lies
    /// (`Config::given_up_checks`: a block refused for a given-up page a few times over).
    pub(crate) check_all: bool,
    /// The retried translation checks its bytes at entry: `publish` found a page of it writable
    /// on the host with no smc slot (SIG2), and asks for the retry with `untracked_retry`.
    pub(crate) check_untracked: bool,
    /// TIER3 [`unitrt`]: publish refused the unit of this entry (its pages changed state after it
    /// was formed): the next round there forms a block. Cleared when that entry is published.
    pub(crate) unit_veto: Option<u64>,
    /// TIER3 [`unitrt`]: entries whose tier-3 translation failed after their cache-loaded
    /// canonical block was dropped: they keep the canonical block the next miss loads.
    pub(crate) tierup_failed: std::collections::BTreeSet<u64>,
    /// OPT-X64: per-target back-edge exit counts while waiting for [`Config::unit_heat`]
    /// under `unit_hot` (bounded at [`UNIT_HEAT_MAX`]).
    pub(crate) unit_heat_map: std::collections::BTreeMap<u64, u16>,
    /// TIER3 hot-entry units ([`Jit::set_unit_hot`], x86-unit.md §7): a miss forms no unit, its
    /// translation is `canon` and a back edge to it tiers it up into one (no persistent cache).
    pub(crate) unit_hot: bool,
    /// [`Jit::set_tc_tierup`]: a back edge into a cache-loaded canonical block tiers it up with
    /// the live Config (option A); off, it stays the cache's block, and a hot target not
    /// translated yet is loaded from the cache like any other.
    tc_tierup: bool,
    /// [`Jit::set_unit_t2_stop`]: a unit stops at a loop head tier 2 holds (`Jit::t2_holds`).
    pub(crate) unit_t2_stop: bool,
    /// Under [`Self::unit_hot`]: the translation being made is a hot entry's, so it may form a unit
    /// and is not `canon`.
    pub(crate) unit_now: bool,
    /// The translation being made is a direct CALL's target ([`Jit::link`] of a BL slot): it
    /// gets a tier-2 function counter ([`Config::tier2_func`], [`Jit::t2f_counts`]).
    pub(crate) t2f_call: bool,
    /// [`Config::max_block_insts_simd`]: the translation being made is the retry of a long
    /// block that was too large (translate.rs), so it stops at `max_block_insts`.
    pub(crate) block_short: bool,
    /// The retry of a block whose code passed a short branch's reach (translate.rs): it stops
    /// at this many guest instructions (0: not a retry).
    pub(crate) block_reach: usize,
    untracked_retry: bool,
    /// Unmapped ranges of ARM64EC code `(addr, end, an EC page there)` whose table entries are
    /// scanned once more when the bitmap stops marking that page ([`Jit::drop_ec_entries`]).
    ec_pending: Vec<(u64, u64, u64)>,
    /// Cause tags of the blocks translated with `VMMATE_X86_WALLPROF_TAGS` (x86-emulator.md
    /// 10.46): guest rip -> (the block's host address, its tag runs). Empty otherwise; an entry
    /// counts only while its block is the one at that host address.
    wall_tags: AddrMap<(usize, profile::TagRuns)>,
    /// A staging translator of [`ahead`]: code on pages not execute-verified yet is
    /// translated (its records are checked page by page when they are loaded). False in every
    /// Jit that runs code.
    pub(crate) ahead_exec: bool,
    /// Set by a staging translation (`ahead_exec`, XA2): the block holds an i386 call whose
    /// target a guest translation predicts from its registers (`translate::pred_operand`), and
    /// its last instruction does not go on at its end (a return, jump, trap or halt).
    pub(crate) ahead_pred: bool,
    pub(crate) ahead_stop: bool,
    /// [`ahead`]'s eager batches: a published block is not entered in the indirect table (it
    /// has not run; [`Jit::lookup`] enters it at its first use), so no hot entry is evicted.
    pub(crate) publish_untabled: bool,
    /// Tier 2's heads asked for and tried ([`tier2`]).
    t2: tier2::T2,
    /// [`Config::jitapp`]: blocks a write fault dropped, by entry, with their host code, until
    /// they are revived ([`Jit::revive`]) or forgotten ([`Jit::dormant_clear`]).
    /// Each entry is its keep's box (the block in [`Keep::parked`]); the table has room for every
    /// kept block, reserved at publish and revive: a write fault parks them in its signal
    /// handler (async-signal context, perhaps on a small alternate signal stack: Rust's, a few
    /// pages, on Linux), where a park moves a pointer and never grows the table.
    dormant: AddrMap<Box<Keep>>,
    /// [`Config::jitapp`]: what reviving each live block needs, by entry (blocks translated
    /// fresh on a page written before; [`keep_of`]).
    keeps: AddrMap<Box<Keep>>,
    /// The guest span of the parked blocks' runs, bounds and native windows: [lo, hi).
    dormant_lo: u64,
    dormant_hi: u64,
    /// [`Config::park_range`]: entries parked since [`Jit::dormant_index`] last ran, in room it
    /// reserved (a park in a write fault's signal handler only pushes); a park that found no
    /// room sets `dormant_unindexed`, and the next forget forgets every parked block.
    dormant_new: Vec<u64>,
    dormant_unindexed: bool,
    /// [`Config::park_range`]: (host page, entry) of every parked block's pages ([`Keep::ends`]),
    /// with pairs of entries that went since (revived, replaced) left until their page is
    /// forgotten or the set is pruned.
    dormant_pages: std::collections::BTreeSet<(u64, u64)>,
    /// A write fault's drop is running ([`Jit::invalidate_written`]): the blocks it drops
    /// are parked. Also the mark of signal context for the switch: nothing it adds to a drop
    /// allocates or frees while it is set.
    parking: bool,
    /// [`Config::jitapp`]: a drop's scratch lists (entries, pages) for its batched unindex,
    /// allocated with the Jit and cleared, never shrunk ([`Jit::unindex_all`]).
    unindex_rips: Vec<u64>,
    unindex_pages: Vec<u64>,
}

/// Is the code at `rip` an x64 system-call stub of ntdll's shape ([`Jit::syscall_stub_target`])?
fn syscall_stub_shape(rip: u64) -> bool {
    const SEQ: [u8; 24] = [
        0x4c, 0x8b, 0xd1, 0xb8, 0, 0, 0, 0, 0xf6, 0x04, 0x25, 0x08, 0x03, 0xfe, 0x7f, 0x01, 0x75,
        0x03, 0x0f, 0x05, 0xc3, 0xcd, 0x2e, 0xc3,
    ];
    if !code_readable(rip) || !code_readable(rip + 16) {
        return false;
    }
    xcopy::read::<24>(rip).is_some_and(|b| b[..4] == SEQ[..4] && b[8..] == SEQ[8..])
}

/// Does the ARM64EC bitmap at `map` (one bit per 4 KiB page of the 47-bit user address
/// space) mark the page of `a`?
fn ec_page(map: u64, a: u64) -> bool {
    if a >> 47 != 0 {
        return false;
    }
    // SAFETY: the bitmap covers the 47-bit user address space (one bit per 4 KiB).
    unsafe { *(map as *const u8).add((a >> 15) as usize) >> ((a >> 12) & 7) & 1 != 0 }
}

// SAFETY: a Jit is used by one thread at a time (one per guest thread or behind a lock); the
// raw data pointer is owned memory.
unsafe impl Send for Jit {}

type Enter = unsafe extern "C" fn(*mut CpuState, usize, *mut u8, usize, *mut u32) -> u64;

enum Step {
    Run(usize),
    Again,
    Exit(Exit),
    /// Ask [`exec`] about this page (outside the lock), then look up again.
    Verify(u64),
    /// A cached block may stand for this rip ([`tc`]): check its guest bytes and pages
    /// outside the lock ([`tc::precheck`]), then look up again with the result.
    Load(u64),
    /// A miss found the lock busy: translate it outside the lock ([`stage`]), then look up
    /// again with the record.
    Stage(u64),
}

/// A lookup's cache precheck result: (rip, its ticket; None: no usable block).
type Pre = Option<(u64, Option<tc::Ticket>)>;

/// Set by the host (vmmate-xtajit): are native bindings or unbindings waiting to be
/// applied to the translation cache? (`extern "C" fn() -> bool`; 0: none.) A cached block
/// is not loaded meanwhile ([`tc`]).
pub static BIND_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn bind_pending() -> bool {
    let f = BIND_PENDING.load(std::sync::atomic::Ordering::Acquire);
    if f == 0 {
        return false;
    }
    // SAFETY: registered by the host with this signature.
    let f: extern "C" fn() -> bool = unsafe { std::mem::transmute(f) };
    f()
}

/// [`Step::Verify`]: may code on the page of `addr` run? `None` = look up again (the page was
/// remembered, or an ATL thunk at `cpu.rip` was run), else the guest fault to raise.
fn verify_page(cpu: &mut CpuState, addr: u64, bits32: bool) -> Option<Exit> {
    use crate::state::fault::{EXEC, STATUS_SHIFT};
    const STATUS_GUARD_PAGE_VIOLATION: u64 = 0x8000_0001;
    match exec::verify(addr) {
        exec::OK => return None,
        exec::UNKNOWN if code_readable(addr) => {
            exec::allow(addr);
            return None;
        }
        exec::UNKNOWN => cpu.fault_info = EXEC,
        exec::GUARD => cpu.fault_info = EXEC | STATUS_GUARD_PAGE_VIOLATION << STATUS_SHIFT,
        v => {
            if v == exec::NO_EXEC_ATL
                && bits32
                && (addr ^ cpu.rip) >> 12 == 0
                && let Some(n) = exec::atl_thunk(cpu.rip)
            {
                // Windows' ATL thunk emulation: the thunk runs although its page may not
                for _ in 0..n {
                    coverage::INTERP_STEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // SAFETY: guest memory (caller's contract for run()).
                    if let Err(f) = unsafe { interp::step(cpu) } {
                        return Some(Exit::Fault(f));
                    }
                }
                return None;
            }
            cpu.fault_info = EXEC;
        }
    }
    cpu.fault_addr = addr;
    Some(Exit::Fault(Fault::PageFault))
}

/// The first word of every block's safe-point check (`ldrb w16, [x28, #PENDING]`,
/// translate.rs), which `Jit::link_entry` skips on forward links.
fn safe_point_word() -> u32 {
    let mut a = Asm::new();
    a.ldr_uoff(1, 16, ST, crate::state::off::PENDING);
    a.code[0]
}

/// The guest instructions of a block's boundaries (a deferred run's second pass repeats its
/// instructions' addresses, x86-emulator.md 10.38).
fn guest_insts(bounds: &[(u32, u64)]) -> usize {
    let mut g: Vec<u64> = bounds.iter().map(|b| b.1).collect();
    g.sort_unstable();
    g.dedup();
    g.len()
}

/// `VMMATE_X86_JIT_DUMP`'s filter: a list of `0x`-prefixed guest addresses selects the blocks
/// holding them; any other value (`1`) dumps every block.
fn dump_wanted(v: &str, bounds: &[(u32, u64)]) -> bool {
    let want: Vec<u64> = v
        .split(',')
        .filter_map(|x| u64::from_str_radix(x.trim().strip_prefix("0x")?, 16).ok())
        .collect();
    want.is_empty() || bounds.iter().any(|&(_, g)| want.contains(&g))
}

/// The boundary counters (CEN1, crates/vmmate-bstats): bumped in the counting copy's table, a
/// relaxed load when counting is off (or on a host without them).
#[inline(always)]
fn bstats_add(c: usize, n: u64) {
    #[cfg(unix)]
    vmmate_bstats::unix::add(c, n);
    #[cfg(not(unix))]
    let _ = (c, n);
}

/// Now (monotonic ns) when counting, else None.
#[inline(always)]
fn bstats_now() -> Option<u64> {
    #[cfg(unix)]
    return vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
    #[cfg(not(unix))]
    None
}

fn bstats_since(t0: u64) -> u64 {
    #[cfg(unix)]
    return vmmate_bstats::unix::mono_ns().saturating_sub(t0);
    #[cfg(not(unix))]
    {
        let _ = t0;
        0
    }
}

/// One translation cache shared by the threads of a process ([`JitThread`] per thread):
/// translation, linking and invalidation under the lock; generated code runs without it.
pub struct SharedJit {
    core: std::cell::UnsafeCell<Jit>,
    /// [`Config::carrier_on`]: generated code is entered with the flags in kind NZCV.
    carrier: bool,
    /// [`Config::may_tear`]: generated code may leave a torn record or uninitialized carrier on
    /// statically dead paths.
    may_tear: bool,
    /// The lock over `core` with [`Config::lock_spin`] 0 (`spin`)...
    pth: std::sync::Mutex<()>,
    /// ...and otherwise (an `os_unfair_lock`, 0 when free).
    unfair: std::cell::UnsafeCell<u32>,
    spin: u32,
    /// Odd while the lock is held: bumped after each take and before each release, for
    /// [`SharedJit::flush_may_matter`]'s lock-free check (no translation overlapped it).
    held: std::sync::atomic::AtomicU64,
    /// As of the last unlock: a flush must take the lock whatever its range, because the cache
    /// watches aliases of code ([`Jit::alias_refresh`]) or has ARM64EC ranges to scan again.
    flush_slow: std::sync::atomic::AtomicBool,
    /// [`Jit::add_exit`]'s addresses, for the run loop's lock-free exit check (H4).
    exit_set: std::sync::Arc<native::ExitSet>,
    /// `Jit::epoch` as of the last unlock (published by [`JitGuard`]'s drop): lets a thread's
    /// run loop reuse what it learnt under the lock while no translation was dropped.
    epoch: std::sync::atomic::AtomicU64,
    /// [`Config::stale_scan`]: the live code caches' (base, size) as of the last unlock, the
    /// current one first, then the older units ([`Config::cache_units`]; (0, 0) after them),
    /// for [`stalescan::entered`] and [`stalescan::exited`] (0 until then, or with the scan off).
    cache_now: [(
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    ); MAX_UNITS],
    /// Its entry in the smc table's owner registry ([`smc::register`]).
    smc: Option<smc::Owner>,
    /// [`stage`]: the staging translators not in use, and how many were made.
    stagers: stage::Pool,
    stagers_made: stage::Made,
}

// SAFETY: the Jit is only touched under the lock (a JitGuard; generated code reads its table
// lock-free; entries are published host-before-guest).
unsafe impl Sync for SharedJit {}
// SAFETY: SharedJit owns its Jit (code cache and tables; per-thread state lives in each
// JitThread, not here), so moving it moves that ownership; all access is through the lock.
unsafe impl Send for SharedJit {}

impl SharedJit {
    pub fn new(cfg: Config) -> std::sync::Arc<Self> {
        let jit = Jit::new(cfg);
        if jit.cfg.unit_cap > 0 {
            funcseed::enable();
        }
        crate::mem::set_split_lock_exact(jit.cfg.split_lock_exact);
        let exit_set = jit.exit_set.clone();
        let carrier = jit.cfg.carrier_on();
        let may_tear = jit.cfg.may_tear();
        let smc_id = smc::register();
        let spin = if cfg!(target_vendor = "apple") {
            jit.cfg.lock_spin
        } else {
            0
        };
        let s = std::sync::Arc::new(SharedJit {
            exit_set,
            carrier,
            may_tear,
            core: std::cell::UnsafeCell::new(jit),
            pth: std::sync::Mutex::new(()),
            unfair: std::cell::UnsafeCell::new(0),
            spin,
            held: std::sync::atomic::AtomicU64::new(0),
            flush_slow: std::sync::atomic::AtomicBool::new(false),
            epoch: std::sync::atomic::AtomicU64::new(0),
            cache_now: Default::default(),
            smc: smc_id,
            stagers: Default::default(),
            stagers_made: Default::default(),
        });
        {
            let mut j = s.lock();
            j.owner = std::sync::Arc::as_ptr(&s);
            j.smc_id = smc_id;
        }
        if let Some(o) = smc_id {
            smc::publish(o, std::sync::Arc::as_ptr(&s));
        }
        s
    }

    /// The translation cache, with SIGUSR1 and SIGQUIT deferred while it is held
    /// ([`defer_signal`]): Wine suspends threads (SuspendThread, the .NET GC) with SIGUSR1, and
    /// a thread suspended while holding this lock would block every other guest thread that
    /// misses the cache, including the suspender itself when it next needs a translation;
    /// Wine ends the other threads of an exiting process with SIGQUIT (`quit_handler` ->
    /// `abort_thread`), and one killed while holding this lock left the exiting thread blocked
    /// on it forever (PowerShell hung at exit in a third of the runs). Both arrive right after
    /// the unlock.
    pub fn lock(&self) -> JitGuard<'_> {
        lock_enter();
        let asked = lockprof::on().then(std::time::Instant::now);
        let pth = if self.spin == 0 {
            Some(match self.pth.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let t0 = bstats_now();
                    let g = self.pth.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(t0) = t0 {
                        bstats_add(vmmate_bstats::col::JIT_LOCK_WAITS, 1);
                        bstats_add(vmmate_bstats::col::JIT_LOCK_WAIT_NS, bstats_since(t0));
                    }
                    g
                }
            })
        } else {
            self.unfair_lock();
            None
        };
        jit_held_enter();
        self.held.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        JitGuard {
            // SAFETY: the lock is held from here until the guard's drop.
            jit: unsafe { &mut *self.core.get() },
            pth,
            shared: self,
            prof: asked.and_then(lockprof::acquired),
        }
    }

    /// [`SharedJit::lock`], and whether it was busy (held by another thread) when asked.
    pub(crate) fn lock_busy(&self) -> (JitGuard<'_>, bool) {
        match self.try_lock() {
            Some(mut g) => {
                g.prof = lockprof::on()
                    .then(std::time::Instant::now)
                    .and_then(lockprof::acquired);
                (g, false)
            }
            None => (self.lock(), true),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<JitGuard<'_>> {
        lock_enter();
        let pth = if self.spin == 0 {
            match self.pth.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    lock_leave();
                    return None;
                }
            }
        } else {
            if !unfair::try_lock(self.unfair.get()) {
                lock_leave();
                return None;
            }
            None
        };
        jit_held_enter();
        self.held.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Some(JitGuard {
            // SAFETY: as in lock.
            jit: unsafe { &mut *self.core.get() },
            pth,
            shared: self,
            prof: None,
        })
    }

    /// Can an instruction-cache flush of `[a, a+n)` drop a translation or need the lock
    /// (xtajit's `VMMATE_X86_FLUSH_FAST=1`: false skips the lock)? Wine reports a flush for every
    /// FlushInstructionCache and protection change; one game made 142k in 450 s and 3 of them dropped
    /// code, each one a take of the translation lock. False only when the smc table says
    /// no page of the range holds a translation ([`smc::commit_may_matter`]: tracking on, nothing
    /// untracked), the cache watches no alias and has no ARM64EC range to scan again, and no lock
    /// holder overlapped the check: a translation made meanwhile could have read the range before
    /// the write the flush reports, one made after it reads the new bytes (a seqlock read on
    /// `held`). A flush of the whole process always matters.
    pub fn flush_may_matter(&self, a: u64, n: u64) -> bool {
        use std::sync::atomic::{Ordering, fence};
        if (a, n) == (0, u64::MAX) {
            return true;
        }
        // (the guest's write before the flush is ordered before the reads below)
        fence(Ordering::SeqCst);
        let s = self.held.load(Ordering::Acquire);
        if s & 1 != 0 || self.flush_slow.load(Ordering::Acquire) {
            return true;
        }
        let may = smc::commit_may_matter(a, n);
        fence(Ordering::Acquire);
        may || self.held.load(Ordering::Relaxed) != s
    }

    /// The unfair lock: a try, then up to `spin` rounds of waiting for the word to read free
    /// and trying again (test and test-and-set: the holder's line is not written meanwhile),
    /// then the kernel wait (which lends the waiter's priority to the holder).
    fn unfair_lock(&self) {
        let w = self.unfair.get();
        if unfair::try_lock(w) {
            return;
        }
        let t0 = bstats_now();
        // SAFETY: the lock word, a u32 only the os_unfair_lock calls write, read as an atomic.
        let word = unsafe { std::sync::atomic::AtomicU32::from_ptr(w) };
        let mut n = self.spin;
        loop {
            std::hint::spin_loop();
            if word.load(std::sync::atomic::Ordering::Relaxed) == 0 && unfair::try_lock(w) {
                break;
            }
            n -= 1;
            if n == 0 {
                unfair::lock(w);
                break;
            }
        }
        if let Some(t0) = t0 {
            bstats_add(vmmate_bstats::col::JIT_LOCK_WAITS, 1);
            bstats_add(vmmate_bstats::col::JIT_LOCK_WAIT_NS, bstats_since(t0));
        }
    }
}

/// `os_unfair_lock` (libSystem) for [`SharedJit`] with [`Config::lock_spin`] on; never
/// called elsewhere (`SharedJit::spin` is 0 there).
mod unfair {
    #[cfg(target_vendor = "apple")]
    unsafe extern "C" {
        fn os_unfair_lock_lock(l: *mut u32);
        fn os_unfair_lock_trylock(l: *mut u32) -> bool;
        fn os_unfair_lock_unlock(l: *mut u32);
    }

    pub(super) fn try_lock(w: *mut u32) -> bool {
        #[cfg(target_vendor = "apple")]
        // SAFETY: `w` is a SharedJit's lock word, alive as long as the SharedJit.
        return unsafe { os_unfair_lock_trylock(w) };
        #[cfg(not(target_vendor = "apple"))]
        unreachable!("{w:p}")
    }

    pub(super) fn lock(w: *mut u32) {
        #[cfg(target_vendor = "apple")]
        // SAFETY: as in try_lock.
        return unsafe { os_unfair_lock_lock(w) };
        #[cfg(not(target_vendor = "apple"))]
        unreachable!("{w:p}")
    }

    /// Only by the thread that holds it (a JitGuard is not Send).
    pub(super) fn unlock(w: *mut u32) {
        #[cfg(target_vendor = "apple")]
        // SAFETY: as in try_lock; held by this thread.
        return unsafe { os_unfair_lock_unlock(w) };
        #[cfg(not(target_vendor = "apple"))]
        unreachable!("{w:p}")
    }
}

/// A ready thread's state for the signal handlers, owned by [`READY_KEY`]: its value is the
/// only way to it ([`block`]), so no thread-local is touched on any path a handler takes (a
/// release build computed thread-local addresses ahead of the tests guarding them).
/// Made by [`make_signals_ready`] outside signal context, freed by the key's
/// destructor ([`free_block`]) after libpthread has set the key's value to null.
#[derive(Default)]
pub(crate) struct ThreadBlock {
    /// The lock's signal deferral: a depth and the signals that arrived while it was held. The
    /// host's SIGUSR1 (suspend) and SIGQUIT (thread exit) handlers ask [`defer_signal`] first;
    /// the last unlock raises what was deferred. (A signal mask did the same with two system
    /// calls per lock: 18 % of a game's samples.)
    lock_depth: std::cell::Cell<u32>,
    deferred: std::cell::Cell<u32>,
    /// This thread's single-step scratch block (start, end), for the fault handler.
    step_scratch: std::cell::Cell<(usize, usize)>,
    /// The embedder's state of this thread ([`host_thread`]: xtajit's XtThread).
    host: std::cell::Cell<usize>,
    /// The alternate signal stack [`install_alt_stack`] mapped for this thread (`(base, len)` of
    /// the mapping, guard page included; `base == 0`: none of ours). Atomics with `len` stored
    /// before `base` so a signal arriving during [`install_alt_stack`] never reads a torn pair.
    alt: (
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    ),
    /// Nesting depth of our signal handlers on this thread ([`SignalGuard`]): [`Jit::reclaim`]
    /// skips while non-zero (no allocation, munmap or free in signal context).
    in_handler: std::sync::atomic::AtomicU32,
    /// Translation-lock hold depth on this thread (`DeferSignals` alone does not raise it).
    jit_held: std::cell::Cell<u32>,
}

/// The least alternate signal stack an emulator thread runs its signal handlers on. std gives
/// its threads SIGSTKSZ (16 KiB on Linux), and a debug build's write-fault SMC drop alone used
/// 16,128 bytes of it (the `dead` insert under `invalidate_blocks_inner` splitting a node).
pub const ALT_STACK_MIN: usize = 64 << 10;

/// Wine's own signal stack (ntdll unix `init_thread_pipe`: `get_signal_stack()`, the TEB's
/// 64 KiB block + teb_size, `signal_stack_size` long). Kept: Wine's fault code tells a nested
/// fault by that range (`is_inside_signal_stack`: the nested-exception abort, the guard-page
/// rule's VMM_FI_SIGSTACK).
fn is_wine_signal_stack(s: &libc::stack_t) -> bool {
    s.ss_sp as usize & 0xffff == 0x3800 && s.ss_size == 0x1_0000 - 0x3800
}

/// Give this thread an alternate signal stack of [`ALT_STACK_MIN`] bytes, mmap'd with a guard
/// page below it, when it has none or a smaller one that is not Wine's. Outside signal context,
/// before the thread's first guest code ([`make_signals_ready`]); recorded in `b` for
/// [`release_alt_stack`]. A failure leaves the thread's stack as it was.
fn install_alt_stack(b: &ThreadBlock) {
    // SAFETY: sigaltstack/mmap/mprotect/munmap on a fresh anonymous mapping of our own; the
    // thread is not on its alternate stack here (sigaltstack fails with EPERM if it were).
    unsafe {
        let mut cur: libc::stack_t = std::mem::zeroed();
        if libc::sigaltstack(std::ptr::null(), &mut cur) != 0 {
            return;
        }
        if cur.ss_flags & libc::SS_DISABLE == 0
            && (cur.ss_size >= ALT_STACK_MIN || is_wine_signal_stack(&cur))
        {
            return;
        }
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let len = ALT_STACK_MIN + page;
        let p = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        if p == libc::MAP_FAILED {
            return;
        }
        let sp = p.cast::<u8>().add(page).cast::<libc::c_void>();
        let ss = libc::stack_t {
            ss_sp: sp,
            ss_flags: 0,
            ss_size: ALT_STACK_MIN,
        };
        if libc::mprotect(sp, ALT_STACK_MIN, libc::PROT_READ | libc::PROT_WRITE) != 0
            || libc::sigaltstack(&ss, std::ptr::null_mut()) != 0
        {
            libc::munmap(p, len);
            return;
        }
        b.alt.1.store(len, std::sync::atomic::Ordering::Relaxed);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        b.alt
            .0
            .store(p as usize, std::sync::atomic::Ordering::Release);
    }
}

/// Unmap this thread's stack from [`install_alt_stack`] at its exit, turning it off first
/// when it is still installed (std's own thread-exit handler may already have turned off
/// whatever stack was current).
fn release_alt_stack(b: &ThreadBlock) {
    let base = b.alt.0.load(std::sync::atomic::Ordering::Acquire);
    if base == 0 {
        return;
    }
    let len = b.alt.1.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the mapping install_alt_stack made on this thread (the key's destructor runs on
    // the exiting thread itself), unmapped once; never while it is the installed stack.
    unsafe {
        let mut cur: libc::stack_t = std::mem::zeroed();
        if libc::sigaltstack(std::ptr::null(), &mut cur) != 0 {
            return;
        }
        if cur.ss_flags & libc::SS_DISABLE == 0 && cur.ss_sp as usize == base + len - ALT_STACK_MIN
        {
            // (macOS wants ss_size at least MINSIGSTKSZ even to turn the stack off)
            let off = libc::stack_t {
                ss_sp: std::ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: ALT_STACK_MIN,
            };
            if libc::sigaltstack(&off, std::ptr::null_mut()) != 0 {
                return;
            }
        }
        libc::munmap(base as *mut libc::c_void, len);
    }
    b.alt.0.store(0, std::sync::atomic::Ordering::Release);
    b.alt.1.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// This thread's alternate signal stack from [`install_alt_stack`]: (lowest usable address,
/// size), None when it has none of ours (a large enough one was already there, or Wine's).
pub fn alt_stack() -> Option<(usize, usize)> {
    let b = block()?;
    let base = b.alt.0.load(std::sync::atomic::Ordering::Acquire);
    if base == 0 {
        return None;
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    let len = b.alt.1.load(std::sync::atomic::Ordering::Relaxed);
    (len >= ALT_STACK_MIN).then(|| (base + len - ALT_STACK_MIN, ALT_STACK_MIN))
}

/// This thread's [`ThreadBlock`], None on a thread that is not ready: a load of READY_KEY and
/// a `pthread_getspecific` (a TSD load on Darwin; async-signal-safe). The block's address comes
/// from that load, so nothing of it can be computed before the test.
fn block() -> Option<&'static ThreadBlock> {
    let k = READY_KEY.load(std::sync::atomic::Ordering::Acquire);
    if k == 0 {
        return None;
    }
    // SAFETY: a key made by make_signals_ready, never deleted; its value is null or this thread's
    // block, which only the key's destructor frees, after the value is null (it lives as long as
    // the calling thread uses it: 'static stands for that).
    unsafe {
        (libc::pthread_getspecific((k - 1) as libc::pthread_key_t) as *const ThreadBlock).as_ref()
    }
}

/// READY_KEY's destructor: libpthread has set this thread's value to null first
/// (_pthread_tsd_cleanup_key), so a handler that runs from now on finds the thread not ready.
extern "C" fn free_block(p: *mut libc::c_void) {
    #[cfg(test)]
    {
        let k = READY_KEY.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: as block()
        if !unsafe { libc::pthread_getspecific((k - 1) as libc::pthread_key_t) }.is_null() {
            BLOCK_DTOR_SAW_VALUE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        BLOCKS_FREED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    // (before the free: a thread-local destructor that locks after this one makes no new block)
    BLOCK_GONE.set(true);
    // SAFETY: the value make_signals_ready stored, from Box::into_raw, freed once (the key's
    // value is null now)
    let b = unsafe { Box::from_raw(p as *mut ThreadBlock) };
    release_alt_stack(&b);
    drop(b);
}

thread_local! {
    /// This thread's [`ThreadBlock`] was freed by READY_KEY's destructor (its exit): none is made
    /// again ([`make_signals_ready`]), so a thread-local destructor that locks after it defers
    /// nothing and leaks nothing. Never read in a signal handler.
    static BLOCK_GONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
static BLOCKS_FREED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
static BLOCK_DTOR_SAW_VALUE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The embedder's pointer for this thread (xtajit: its XtThread), 0 when none or when the thread
/// is not ready. No thread-local: signal handlers read it.
pub fn host_thread() -> usize {
    block().map_or(0, |b| b.host.get())
}

/// Set this thread's [`host_thread`] (a thread that is not ready keeps none: make it ready
/// first, [`make_signals_ready`]).
pub fn set_host_thread(p: usize) {
    if let Some(b) = block() {
        b.host.set(p);
    }
}

/// Touch this thread's thread-locals that are not in its [`ThreadBlock`] (thread-local storage
/// is set up lazily, and the first touch must not happen inside a signal handler).
pub fn init_thread_signals() {
    // (black_box: a read whose value is unused is optimised away, and with it the access
    // that creates the storage; a release build crashed on exactly that, 10.21)
    std::hint::black_box(cache::write_depth());
}

/// From a signal handler: does this thread hold the translation lock? Its [`ThreadBlock`]'s
/// depth (no block: not ready, so no lock of ours); no thread-local is touched.
pub(crate) fn holds_lock_signal() -> bool {
    block().is_some_and(|b| b.lock_depth.get() != 0)
}

/// From a signal handler: does this thread hold the translation lock itself (excluding
/// [`DeferSignals`] alone)? No thread-local is touched.
pub fn holds_translation_lock() -> bool {
    block().is_some_and(|b| b.jit_held.get() != 0)
}

/// Unready threads currently inside a [`SignalGuard`] (no [`ThreadBlock`] yet: e.g. a foreign
/// thread taking an SMC fault under `VMMATE_X86_SMC_FOREIGN=0`, whose `lock_enter` readies a
/// block mid-handler, or an exiting thread after `free_block`). Fixed-size, lock-free, no
/// allocation, no thread-local (async-signal-safe). Each active unready guard claims one slot
/// holding `pthread_self() as u64` (nested signals on the same unready thread take distinct
/// slots); if all slots are full, `UNREADY_OVERFLOW` fails safe by reporting in-handler until
/// those guards drop.
const UNREADY_SLOTS: usize = 64;
static UNREADY_ACTIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static UNREADY_OVERFLOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static UNREADY_TIDS: [std::sync::atomic::AtomicU64; UNREADY_SLOTS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; UNREADY_SLOTS];

fn signal_self_tid() -> u64 {
    // SAFETY: pthread_self has no preconditions (async-signal-safe: a register read).
    unsafe { libc::pthread_self() as u64 }
}

enum SignalSlot {
    Block(&'static ThreadBlock),
    Unready(usize),
    Overflow,
}

/// Marks this thread as inside a signal handler for its scope ([`ThreadBlock::in_handler`], or a
/// lock-free slot in [`UNREADY_TIDS`] when the thread has no [`ThreadBlock`] yet):
/// [`Jit::reclaim`] skips while non-zero, regardless of `SA_ONSTACK`, including when `lock_enter`
/// readies a `ThreadBlock` mid-handler (`VMMATE_X86_SMC_FOREIGN=0`). Async-signal-safe (no
/// allocation, no locks, no thread-local). Must be dropped before chaining to a previous handler
/// or Wine continuation that may leave without returning (`siglongjmp`, `abort_thread`).
pub struct SignalGuard(SignalSlot);

impl SignalGuard {
    pub fn enter() -> Self {
        use std::sync::atomic::{Ordering, compiler_fence};
        if let Some(b) = block() {
            b.in_handler.fetch_add(1, Ordering::Relaxed);
            compiler_fence(Ordering::SeqCst);
            return SignalGuard(SignalSlot::Block(b));
        }
        UNREADY_ACTIVE.fetch_add(1, Ordering::Relaxed);
        let tid = signal_self_tid();
        if tid != 0 {
            let start = ((tid >> 12) ^ (tid >> 4)) as usize % UNREADY_SLOTS;
            for k in 0..UNREADY_SLOTS {
                let i = (start + k) % UNREADY_SLOTS;
                if UNREADY_TIDS[i]
                    .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    compiler_fence(Ordering::SeqCst);
                    return SignalGuard(SignalSlot::Unready(i));
                }
            }
        }
        UNREADY_OVERFLOW.fetch_add(1, Ordering::Relaxed);
        compiler_fence(Ordering::SeqCst);
        SignalGuard(SignalSlot::Overflow)
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        use std::sync::atomic::{Ordering, compiler_fence};
        compiler_fence(Ordering::SeqCst);
        match self.0 {
            SignalSlot::Block(b) => {
                b.in_handler.fetch_sub(1, Ordering::Relaxed);
            }
            SignalSlot::Unready(i) => {
                UNREADY_TIDS[i].store(0, Ordering::Release);
                UNREADY_ACTIVE.fetch_sub(1, Ordering::Relaxed);
            }
            SignalSlot::Overflow => {
                UNREADY_OVERFLOW.fetch_sub(1, Ordering::Relaxed);
                UNREADY_ACTIVE.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// Is this thread inside one of our [`SignalGuard`] scopes (block depth or unready-thread slot)?
fn signal_guard_active() -> bool {
    use std::sync::atomic::Ordering;
    if block().is_some_and(|b| b.in_handler.load(Ordering::Relaxed) != 0) {
        return true;
    }
    if UNREADY_ACTIVE.load(Ordering::Relaxed) == 0 {
        return false;
    }
    if UNREADY_OVERFLOW.load(Ordering::Relaxed) != 0 {
        return true;
    }
    let tid = signal_self_tid();
    tid == 0
        || UNREADY_TIDS
            .iter()
            .any(|s| s.load(Ordering::Relaxed) == tid)
}

/// Current stack pointer of the calling thread (async-signal-safe, no memory access).
#[inline(always)]
fn current_sp() -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        let sp: usize;
        // SAFETY: reading the stack pointer has no side effects.
        unsafe {
            std::arch::asm!(
                "mov {sp}, sp",
                sp = out(reg) sp,
                options(nomem, nostack, preserves_flags),
            );
        }
        sp
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let local = 0usize;
        std::hint::black_box(&local as *const usize as usize)
    }
}

/// Is this thread currently executing on its alternate signal stack?
///
/// Backstop for [`in_signal_handler`] while a chained previous handler or Wine continuation runs
/// after [`SignalGuard`] was dropped: clears itself automatically on
/// `siglongjmp` because `sp` leaves the alternate stack. Uses [`ThreadBlock::alt`] with no
/// syscall when the stack is ours; otherwise falls back to a query-only `sigaltstack(NULL, &cur)`
/// (async-signal-safe) for Wine's signal stack or a pre-existing large-enough stack.
fn on_alt_signal_stack() -> bool {
    let sp = current_sp();
    if let Some((lo, size)) = alt_stack() {
        return sp.checked_sub(lo).is_some_and(|off| off < size);
    }
    // SAFETY: all-zero is a valid stack_t.
    let mut cur: libc::stack_t = unsafe { std::mem::zeroed() };
    // SAFETY: a query only (no new stack), into a local; async-signal-safe.
    if unsafe { libc::sigaltstack(std::ptr::null(), &mut cur) } != 0 {
        return false;
    }
    if cur.ss_flags & libc::SS_DISABLE == 0 && cur.ss_size != 0 {
        let lo = cur.ss_sp as usize;
        return sp.checked_sub(lo).is_some_and(|off| off < cur.ss_size);
    }
    false
}

/// Is this thread inside a signal handler ([`SignalGuard`] or executing on its alternate signal
/// stack)?
pub(crate) fn in_signal_handler() -> bool {
    signal_guard_active() || on_alt_signal_stack()
}

/// Test hook (`test-hooks`): is the calling thread currently inside a [`SignalGuard`] scope
/// (guard depth or unready-thread slot only, excluding the alternate-stack `sp` backstop)?
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn signal_guard_depth_now() -> bool {
    signal_guard_active()
}

/// Test hook (`test-hooks`): is the calling thread currently in signal context
/// ([`in_signal_handler`]: [`SignalGuard`] or alternate-stack `sp` backstop)?
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn in_signal_handler_now() -> bool {
    in_signal_handler()
}

/// The pthread key whose value is a ready thread's [`ThreadBlock`] ([`make_signals_ready`];
/// key + 1, 0 before the first thread was made ready). Its destructor frees the block at thread
/// exit; libpthread nulls the value before it calls it, and cleans the dynamic keys (this one)
/// before dyld's thread-local storage in each pass, so a handler sees null or a live block in
/// every order (REV-xo1 LOW 3: the value used to point into the thread-local storage).
static READY_KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// May a signal handler use this thread's state, i.e. does its [`ThreadBlock`] exist? dyld
/// creates an image's thread-local storage at a thread's first access, with malloc: a handler
/// doing that first access on top of malloc aborts (`_os_unfair_lock_recursive_abort`,
/// x86-emulator.md 10.21). `pthread_getspecific` is a plain load (async-signal-safe).
pub fn signals_ready() -> bool {
    block().is_some()
}

/// Make this thread's thread-locals exist with the suspend and exit signals blocked (`extra`
/// touches the caller's; one Mach-O image's are created together), then give it its
/// [`ThreadBlock`] ([`signals_ready`] from then on) and, when it needs one, its alternate signal
/// stack ([`install_alt_stack`]). When already done: an atomic load and a `pthread_getspecific`;
/// the first time two `pthread_sigmask` calls, the block's allocation and the stack's mapping.
pub fn make_signals_ready(extra: fn()) {
    if signals_ready() || BLOCK_GONE.get() {
        return;
    }
    // SAFETY: plain signal-mask and pthread-key calls on this thread.
    unsafe {
        let mut block: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut block);
        libc::sigaddset(&mut block, libc::SIGUSR1);
        libc::sigaddset(&mut block, libc::SIGQUIT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old);
        static KEY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        if READY_KEY.load(std::sync::atomic::Ordering::Acquire) == 0 {
            let _g = KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if READY_KEY.load(std::sync::atomic::Ordering::Acquire) == 0 {
                let mut k: libc::pthread_key_t = 0;
                if libc::pthread_key_create(&mut k, Some(free_block)) == 0 {
                    READY_KEY.store(k as usize + 1, std::sync::atomic::Ordering::Release);
                } else {
                    // without the key no handler may defer (it cannot tell a thread whose
                    // thread-locals exist): not a state to run guest code in
                    eprintln!("vmmate-x86: pthread_key_create failed: suspension is unsafe");
                    libc::abort();
                }
            }
        }
        init_thread_signals();
        extra();
        let k = READY_KEY.load(std::sync::atomic::Ordering::Acquire);
        if k != 0 {
            let b = Box::into_raw(Box::new(ThreadBlock::default()));
            if libc::pthread_setspecific((k - 1) as libc::pthread_key_t, b.cast::<libc::c_void>())
                != 0
            {
                // not ready: the handlers defer nothing on this thread (lock_enter)
                drop(Box::from_raw(b));
            } else {
                install_alt_stack(&*b);
            }
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
    }
}

/// This thread's single step ran: its scratch block may go with its cache, and other code be
/// mapped at the address.
fn step_scratch_done() {
    if let Some(b) = block() {
        b.step_scratch.set((0, 0));
    }
}

/// Where the fault handler puts the plain form of a misaligned access at `pc`, when that is in
/// this thread's single-step scratch block (fault.rs `plain_access`): the words behind it.
pub(crate) fn step_scratch_stub(pc: usize) -> Option<usize> {
    let end = block()?.step_scratch.get().1;
    in_step_scratch(pc).then_some(end)
}

/// Is `pc` inside this thread's single-step scratch block ([`ThreadBlock`]: the fault handler
/// asks it)?
pub(crate) fn in_step_scratch(pc: usize) -> bool {
    block().is_some_and(|b| {
        let (s, e) = b.step_scratch.get();
        pc >= s && pc < e
    })
}

/// Test hook: called once, by the first run loop iteration to pass it, with the
/// thread's state right after the loop read its request byte and before it takes a request
/// (`extern "C" fn(*mut CpuState)`; 0: none, cleared when called): where another thread's kick
/// lands between the read and the take (tests/split_lock_native.rs).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static AFTER_REQUEST_READ: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Test hook: called with the guest address of a translation after it was translated and
/// before its pages are write-protected (`extern "C" fn(u64)`; 0: none): where another thread's
/// write races with the protection.
#[doc(hidden)]
pub static PUBLISH_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Test hook (per-instruction translation checks with mutation, tests/mutation.rs): 0 off;
/// otherwise every translation records the host words of its translated instruction number
/// `(value >> 40) & 0xff` (0: the first) in [`MUTATE_WORDS`], and `(word + 1) | operator << 32`
/// in the low bits (see [`mutate_word`]) breaks that word of it before the block is published.
/// Never set outside tests.
#[doc(hidden)]
pub static MUTATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Test hook: under [`Config::split_lock_exact`] the resume stub built while this is
/// non-zero looks at its kick first and stores its in-emulator byte after a spin of this many
/// iterations, with no later look (the store-load order broken on purpose: the store seen after
/// the load, as a store buffer may show it). tests/split_lock_native.rs's mutation arm; 0, the
/// stubs as without it. Never set outside tests.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static SPLIT_WIDEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// [`MUTATE`]: measure only (with the instruction number in bits 40..48).
#[doc(hidden)]
pub const MUTATE_MEASURE: u64 = 1 << 63;
/// The words [`MUTATE`] may break in the last translation's chosen instruction (relocated and
/// patched words excluded): (index into its code, the word as generated).
#[doc(hidden)]
pub static MUTATE_WORDS: std::sync::Mutex<Vec<(u32, u32)>> = std::sync::Mutex::new(Vec::new());
/// Translations [`MUTATE`] recorded (a form's code must be one translation).
#[doc(hidden)]
pub static MUTATE_RECORDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A mutation of one A64 word (operator 0: a NOP in its place; 1: the condition of a
/// conditional branch, select or compare inverted; 2: bit 5 flipped, the lowest bit of the
/// first source register field (Rn) in most data-processing and load/store words, an
/// immediate bit in MOVZ/MOVK, ADR and literal loads; 3: the lowest bit of the destination
/// register field flipped). None when the operator does not apply to the word.
#[doc(hidden)]
pub fn mutate_word(w: u32, op: u32) -> Option<u32> {
    const NOP: u32 = 0xd503_201f;
    match op {
        0 => (w != NOP).then_some(NOP),
        // B.cond: cond in bits 0-3; CSEL/CSINC/CSINV/CSNEG (x0011010100) and CCMP/CCMN
        // (x0111010010): cond in bits 12-15. AL/NV (14/15) have no inverse.
        1 if w & 0xff00_0010 == 0x5400_0000 && w & 0xe != 0xe => Some(w ^ 1),
        1 if (w & 0x1fe0_0000 == 0x1a80_0000 || w & 0x1fe0_0000 == 0x1a40_0000)
            && (w >> 12) & 0xe != 0xe =>
        {
            Some(w ^ (1 << 12))
        }
        // data processing (register and immediate) and loads/stores: Rn in bits 5-9, Rd/Rt
        // in bits 0-4. Not when the flip makes Rn x30 (from XZR/SP) or x18 (from x19): those
        // hold no value of generated code's (x30: a host return address into the Rust caller
        // of `enter` or into the code cache, which moves with the binary's layout and ASLR;
        // x18: the platform register), so such a mutant was caught or not depending on the
        // build and the run (2026-10-19: `imul %rcx,%rax` one over its bound in check.sh's
        // workspace build only, `csinc w17, wzr, wzr` reading w30).
        2 if is_data_or_mem(w) && !matches!((w >> 5) & 0x1f, 31 | 19) => Some(w ^ (1 << 5)),
        3 if is_data_or_mem(w) => Some(w ^ 1),
        _ => None,
    }
}

fn is_data_or_mem(w: u32) -> bool {
    let op0 = (w >> 25) & 0xf;
    // 100x data processing (immediate), x101 data processing (register), x1x0 loads and
    // stores, x111 SIMD and FP data processing
    op0 & 0xe == 0x8 || op0 & 0x7 == 0x5 || op0 & 0x5 == 0x4 || op0 & 0x7 == 0x7
}

/// Translations whose guest bytes changed between the decoder's read and the write
/// protection, translated again (`VMMATE_X86_STATS`).
pub static SMC_RACES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Protect calls the flag look-ahead made before reading a page that was not yet protected or
/// read-only with this translator among its owners (`VMMATE_X86_STATS`).
pub static AHEAD_PROTECTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Translations refused at publish because a page their look-ahead read was given up or left
/// writable with no smc slot (translated again, a fresh one without look-ahead;
/// `VMMATE_X86_STATS`).
pub static AHEAD_LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [`Config::jitapp`] (`VMMATE_X86_STATS`): blocks a write fault dropped that were parked
/// with their host code; parked blocks revived without a translation; refused because a page
/// of theirs was left untracked or given up; refused because their bytes changed; forgotten
/// (another change to their code, a new exit or binding, the cache replaced, the cap).
pub static JITAPP_PARKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JITAPP_REVIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JITAPP_REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JITAPP_STALE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static JITAPP_FORGOTTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [`Config::jitapp`] (`VMMATE_X86_STATS`, OCTANE-JIT 1.2): [`JITAPP_FORGOTTEN`] by the cause of
/// the drop that forgot them ([`CHURN_FLUSH`]: the host's invalidations, a free, a protection
/// change or an instruction-cache flush alike; [`CHURN_SMC`], [`CHURN_OTHER`]: a new exit or
/// binding, the cap, the cache replaced; [`CHURN_EVICT`]).
pub static JITAPP_FORGOTTEN_BY: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];
/// [`Config::jitapp`] (`VMMATE_X86_STATS`): blocks a write fault dropped without parking them
/// for want of room (the cap, or the table's reserved room), as with the switch off.
pub static JITAPP_FULL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A translator of the process was made with [`Config::jitapp`] on (`VMMATE_X86_STATS`: the
/// switch as the Config has it, `VMMATE_X86_LEVERS_FORCE` included).
pub static JITAPP_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// [`Config::jitapp`]: blocks kept parked at most (beyond it all are forgotten).
const DORMANT_MAX: usize = 1 << 15;
/// Blocks at most whose guest bytes one block keeps for [`Jit::revive`] (larger: never parked).
const KEEP_MAX_BYTES: usize = 4096;
/// [`Config::jitapp`]: room of a drop's batched unindex lists (entries, pages); a drop with more
/// unindexes the rest one by one, as with the switch off.
const UNINDEX_RIPS: usize = 1024;
const UNINDEX_PAGES: usize = 4096;

/// [`Config::jitapp`]: what [`Jit::revive`] needs of a block just published from `hashed`
/// (its hash `hash`) and the look-ahead runs `ahead`: their bytes, read now (its pages are
/// write-protected and its bytes were checked against `hash` after that, under the lock, so
/// they are what it was translated from; checked again here). None when there is too much
/// to keep or the bytes do not hash to `hash`.
fn keep_of(
    host: usize,
    hashed: &[(u64, u8)],
    hash: u64,
    ahead: &[(u64, u64)],
    body: Option<u32>,
) -> Option<Box<Keep>> {
    if hashed.is_empty() {
        return None;
    }
    let mut runs: Vec<(u64, u32)> = Vec::with_capacity(hashed.len() + ahead.len());
    let mut total = 0usize;
    for (a, n) in hashed
        .iter()
        .map(|&(a, n)| (a, u64::from(n)))
        .chain(ahead.iter().map(|&(a, e)| (a, e.saturating_sub(a))))
    {
        total = total.checked_add(usize::try_from(n).ok()?)?;
        if total > KEEP_MAX_BYTES {
            return None;
        }
        runs.push((a, n as u32));
    }
    let mut bytes = vec![0u8; total];
    let mut at = 0usize;
    for &(a, n) in &runs {
        let n = n as usize;
        if !xcopy::copy(&mut bytes[at..at + n], a) {
            return None;
        }
        at += n;
    }
    let hashed_len: usize = hashed.iter().map(|&(_, n)| n as usize).sum();
    if translate::hash_of(hashed, &bytes[..hashed_len]) != Some(hash) {
        return None;
    }
    Some(Box::new(Keep {
        host,
        runs: runs.into_boxed_slice(),
        bytes: bytes.into_boxed_slice(),
        body,
        tags: None,
        parked: None,
    }))
}

/// Empty `m`: cleared in place while it is small or mostly full, else replaced by an empty
/// map (a clear writes every control byte of its capacity).
fn shrink_clear<V>(m: &mut AddrMap<V>) {
    if m.capacity() > 256 && m.len() * 4 < m.capacity() {
        *m = AddrMap::default();
    } else {
        m.clear();
    }
}

/// Test hook: called with the thread's state right before a single-step block runs
/// (`extern "C" fn(*mut CpuState)`; 0: none).
#[doc(hidden)]
pub static STEP_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Test hook: called by the block-entry helper of `Config::trace_blocks` (Rust code called
/// from generated code, outside the interpreter helper's fault window: tests/fault_host_code.rs;
/// `extern "C" fn()`; 0: none).
#[doc(hidden)]
pub static TRACE_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// At process exit: save the persistent translated-code cache's new blocks ([`tc`]).
pub fn tc_finish() {
    tc::finish();
}

/// Test hook: one checkpoint of the persistent cache now (`full`: as when the recording cap
/// is near), as its background thread runs it ([`tc`]).
#[doc(hidden)]
pub fn tc_test_checkpoint(full: bool) -> TcCkpt {
    tc::checkpoint(full)
}

/// Test hook: the checkpoints' deferral parameters (file size below which a file is always
/// written, delta ratio, the process's bound in bytes, the age bound in seconds).
#[doc(hidden)]
pub fn tc_test_defer_params(small_file: u64, ratio: u64, max_bytes: u64, max_age_s: u64) {
    tc::set_defer_params(tc::DeferParams {
        small_file,
        ratio,
        max_bytes,
        max_age_s,
    });
}

/// Test hook: the exit's dropped work (images whose file was locked, images past the exit's
/// bound, their blocks, and blocks a checkpoint dropped because the exit had taken the state).
#[doc(hidden)]
pub fn tc_test_exit_stats() -> (u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        tc::EXIT_LOCKED_OUT.load(Relaxed),
        tc::EXIT_LATE.load(Relaxed),
        tc::EXIT_DROPPED_BLOCKS.load(Relaxed),
        tc::CKPT_DROPPED_BLOCKS.load(Relaxed),
    )
}

/// Test hook: the block rvas of the cache file at `path` (format 7) if it validates under
/// this environment's secret and the codegen key of `cfg`; None if it does not.
#[doc(hidden)]
pub fn tc_test_file_rvas(path: &std::path::Path, cfg: &Config) -> Option<Vec<u32>> {
    // (the configuration the process's Jits run with: its codegen key names the file)
    tc::test_file_rvas(path, &levers_forced(*cfg))
}

/// `cfg` with `VMMATE_X86_LEVERS_FORCE=<list>`'s levers on (tests: the gate's levers and ic
/// passes, x86-emulator.md 10.47): every Jit runs with them, whatever its Config says. Read only
/// in builds with the test-hooks feature (this crate's own tests), never by the engine.
pub(crate) fn levers_forced(cfg: Config) -> Config {
    #[cfg(feature = "test-hooks")]
    if let Ok(v) = std::env::var("VMMATE_X86_LEVERS_FORCE") {
        return cfg.with_levers(&v).unwrap_or_else(|| {
            eprintln!("vmmate-x86: VMMATE_X86_LEVERS_FORCE={v}: unknown lever, ignored");
            cfg
        });
    }
    cfg
}

/// `cfg` as a Jit runs it under [`Config::fault_flags`]: with x64 flags live across calls and
/// returns (the code after a RET may fault before it writes a flag). Tier 2 stays: its regions'
/// flag liveness takes every fault site as a reader of every flag, as tier 1's does
/// (`tier2::lower`'s liveness through `translate::flag_rw_faults`), so a guest fault's deopt
/// stub writes the guest's flags. The levers that
/// shape the block's own liveness stay: call continuations read every flag at the CALL (its
/// push may fault), Jcc chains on NZCV and CF into INC/DEC elide a record only where the
/// faults' liveness (`translate::flag_rw_faults`) says no flag is read. Unchanged with the
/// switch off.
fn fault_flags_refusals(cfg: Config) -> Config {
    if !cfg.fault_flags {
        return cfg;
    }
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !cfg.x64_flags_calls && !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "vmmate-x86: VMMATE_X86_FAULT_FLAGS overrides VMMATE_X86_X64_FLAGS_CALLS=0 (x64 flags live across calls; VMMATE_X86_FAULT_FLAGS=0 lifts it)"
        );
    }
    Config {
        x64_flags_calls: true,
        ..cfg
    }
}

/// Test hook: translate the block at `rip` (mapped, readable) without publishing it: (host
/// bytes of its code, its inline caches, the guest end of its bytes), or None when it does not
/// translate (tests/xcodegen.rs `ic_code_growth`).
#[doc(hidden)]
pub fn test_translate_size(jit: &mut Jit, rip: u64) -> Option<(usize, usize, u64)> {
    let o = translate::translate(jit, rip).ok()?;
    Some((o.code.len() * 4, o.ics.len(), o.guest_end))
}

/// Test hook: every block in `jit`'s cache as (guest entry, guest end, host code words), in
/// guest-entry order (tests/fp_mode.rs compares the code two configurations generate).
#[doc(hidden)]
pub fn test_block_code(jit: &Jit) -> Vec<(u64, u64, Vec<u32>)> {
    let mut v: Vec<(u64, u64, Vec<u32>)> = jit
        .blocks
        .iter()
        .map(|(&rip, b)| {
            // SAFETY: the block's code lies in the cache, mapped readable while `jit` lives.
            let w = unsafe { std::slice::from_raw_parts(b.host as *const u32, b.host_len / 4) };
            (rip, b.guest_end, w.to_vec())
        })
        .collect();
    v.sort_unstable_by_key(|b| b.0);
    v
}

/// Test hook: the code of the block at `rip` (mapped, readable) translated without publishing
/// it, the words that depend on where things are zeroed (branches to stubs, host values, link
/// slots, guest addresses derived from the block's own rip): tests/x87_f64_code.rs compares
/// it across builds.
#[doc(hidden)]
pub fn test_translate_words(jit: &mut Jit, rip: u64) -> Option<Vec<u32>> {
    let o = translate::translate(jit, rip).ok()?;
    let mut w = o.code;
    let mut zero = |at: usize, n: usize| {
        for x in w.iter_mut().skip(at).take(n) {
            *x = 0;
        }
    };
    for &(off, ..) in &o.relocs {
        zero(off as usize / 4, 1);
    }
    for &(off, _) in &o.hrelocs {
        zero(off as usize / 4, 4);
    }
    for &(off, ..) in &o.slots {
        zero(off as usize / 4, 1);
    }
    for &k in o.grelocs.iter().flatten() {
        zero(k as usize, 4);
    }
    Some(w)
}

/// Test hook (XPERF-DISPATCH, docs/designs/x86-dispatch2.md): `code` placed once (64 KiB
/// aligned) and its first block translated there by each of `jits`; each translation's words,
/// with the per-translation host addresses (helper instructions', as `tags_check`) zeroed, or
/// None where it does not translate. Nothing is placed in a cache.
#[doc(hidden)]
pub fn codegen_words(jits: &mut [&mut Jit], code: &[u8]) -> Vec<Option<Vec<u32>>> {
    const SPAN: usize = 0x10000;
    assert!(code.len() < SPAN / 2);
    // SAFETY: a fresh anonymous mapping, unmapped below; nothing else uses it.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * SPAN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(m != libc::MAP_FAILED);
    let at = (m as u64).next_multiple_of(SPAN as u64);
    // SAFETY: inside the mapping (code.len() < SPAN from a 64 KiB boundary within it).
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
    let words = words_at(jits, at);
    // SAFETY: the mapping made above.
    unsafe { libc::munmap(m, 2 * SPAN) };
    words
}

/// [`codegen_words`]'s translations of the code at `at`.
fn words_at(jits: &mut [&mut Jit], at: u64) -> Vec<Option<Vec<u32>>> {
    jits.iter_mut()
        .map(|jit| {
            jit.clear_memos();
            let out = translate::translate(jit, at).ok()?;
            let mut w = out.code;
            for r in &out.hrelocs {
                for k in 0..4 {
                    if let Some(x) = w.get_mut(r.0 as usize / 4 + k) {
                        *x = 0;
                    }
                }
            }
            Some(w)
        })
        .collect()
}

/// Test hook (tests/callinl_big): [`codegen_words`] of the code already at `at` (the
/// test window, with its image mark and protection), placed nowhere.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn codegen_words_in_place(jits: &mut [&mut Jit], at: u64) -> Vec<Option<Vec<u32>>> {
    words_at(jits, at)
}

/// Test hook (CALLINL-U, the word-for-word pin of tests/callinl_words.rs):
/// [`codegen_words`] with `code` placed at `at` (64 KiB aligned, 128 KiB free there), so a
/// host's words do not depend on where a mapping landed. None when the kernel does not map the
/// hint there (taken, or a range macOS reserves).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn codegen_words_at(
    jits: &mut [&mut Jit],
    code: &[u8],
    at: u64,
) -> Option<Vec<Option<Vec<u32>>>> {
    const SPAN: usize = 0x10000;
    assert!(code.len() < SPAN && at.is_multiple_of(SPAN as u64));
    // SAFETY: an anonymous mapping at a hint (no MAP_FIXED: nothing mapped is replaced),
    // unmapped below.
    let m = unsafe {
        libc::mmap(
            at as *mut libc::c_void,
            2 * SPAN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if m == libc::MAP_FAILED {
        return None;
    }
    if m as u64 != at {
        // SAFETY: the mapping just made, elsewhere.
        unsafe { libc::munmap(m, 2 * SPAN) };
        return None;
    }
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
    let words = words_at(jits, at);
    // SAFETY: the mapping made above.
    unsafe { libc::munmap(m, 2 * SPAN) };
    Some(words)
}

/// Test hook: translate the block at `rip` without publishing it: its code words (unplaced:
/// branches out of the block are zero words) and whether it is a tier-1 local region
/// (`Config::region_max`; tests/xregion.rs).
#[doc(hidden)]
pub fn test_translate_code(jit: &mut Jit, rip: u64) -> Option<(Vec<u32>, bool)> {
    let o = translate::translate(jit, rip).ok()?;
    Some((o.code, o.region))
}

/// Test hook (OPT-OCTANE S-1b): translate the block at `rip` after resetting `ahead` and
/// `dry_reads`/`dry_bytes` (as [`Jit::compile_inner`] does), returning
/// `(code, ahead.len(), dry_reads.len(), dry_bytes.len())`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn test_translate_lookahead(
    jit: &mut Jit,
    rip: u64,
    track_reads: bool,
) -> Option<(Vec<u32>, usize, usize, usize)> {
    struct TrackGuard<'a> {
        jit: &'a mut Jit,
        saved: bool,
    }
    impl Drop for TrackGuard<'_> {
        fn drop(&mut self) {
            self.jit.track_reads = self.saved;
        }
    }
    let saved = jit.track_reads;
    let guard = TrackGuard { jit, saved };
    guard.jit.track_reads = track_reads;
    guard.jit.ahead.clear();
    guard.jit.dry_reads.clear();
    guard.jit.dry_bytes.clear();
    guard.jit.dry_ec.clear();
    guard.jit.dry_pred = false;
    guard.jit.dry_limited = false;
    guard.jit.dry_bad = false;
    translate::translate(guard.jit, rip).ok().map(|o| {
        assert!(
            !guard.jit.dry_bad,
            "test_translate_lookahead: dry_bad set while translating {rip:#x}"
        );
        (
            o.code,
            guard.jit.ahead.len(),
            guard.jit.dry_reads.len(),
            guard.jit.dry_bytes.len(),
        )
    })
}

#[cfg(feature = "test-hooks")]
static TEST_IMAGES: std::sync::Mutex<Vec<std::ops::Range<u64>>> = std::sync::Mutex::new(Vec::new());

/// Test hook (`Config::region_max`): `[base, base + len)` counts as a mapped PE image in every
/// Jit of the process ([`Jit::in_image`]), for fixtures that run code from anonymous memory.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn test_image(base: u64, len: u64) {
    TEST_IMAGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(base..base.saturating_add(len));
}

/// Test hook (x86-tso-cache.md, the oracle for position-independent records): `code` placed
/// at two addresses `delta` apart (64 KiB multiple, both above 4 GiB) and translated at both
/// by `jit`; the first translation, its tagged guest addresses moved by `delta`, must equal
/// the second word for word (host-relocated words aside), with its bounds and slots moved
/// likewise. Ok(None): the block is not position-independent (`Out::grelocs` None), Ok(Some(n)):
/// equal, n guest addresses tagged; Err: what differs.
#[doc(hidden)]
pub fn tc_shift_check(jit: &mut Jit, code: &[u8], delta: u64) -> Result<Option<usize>, String> {
    const SPAN: usize = 0x10000;
    assert!(delta.is_multiple_of(SPAN as u64) && delta > 0 && code.len() < SPAN / 2);
    let len = delta as usize + SPAN;
    // SAFETY: a fresh anonymous mapping, unmapped below; nothing else uses it.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len + SPAN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(m != libc::MAP_FAILED);
    let a = (m as u64).next_multiple_of(SPAN as u64);
    let b = a + delta;
    let start = SPAN as u64 / 4;
    for at in [a, b] {
        // SAFETY: inside the mapping (start + code.len() < SPAN from a 64 KiB boundary)
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), (at + start) as *mut u8, code.len())
        };
    }
    // (live_in's memos are per address: a mapping at an address used before holds new bytes)
    // What each translation read (instructions, live_in's look-ahead): the cache saves a
    // block position-independent only when all of it lies in the image (tc::Pic), here the
    // copy's 64 KiB window.
    let saved_track = jit.track_reads;
    jit.track_reads = true;
    let mut inside = true;
    let mut one = |jit: &mut Jit, base: u64| {
        jit.clear_memos();
        jit.dry_reads.clear();
        jit.dry_bytes.clear();
        let r = translate::translate(jit, base + start);
        inside &= jit
            .dry_reads
            .iter()
            .all(|&(x, n)| x >= base && x + n as u64 <= base + SPAN as u64);
        r
    };
    let ra = one(jit, a);
    let rb = one(jit, b);
    jit.clear_memos();
    jit.dry_reads.clear();
    jit.dry_bytes.clear();
    jit.track_reads = saved_track;
    // SAFETY: the mapping made above.
    unsafe { libc::munmap(m, len + SPAN) };
    let (x, y) = match (ra, rb) {
        (Ok(x), Ok(y)) => (x, y),
        (Err(()), Err(())) => return Ok(None),
        _ => return Err("translated at one base only".into()),
    };
    if !inside {
        // (read outside the image: saved bound to its base, never moved)
        return Ok(None);
    }
    let (Some(gx), Some(gy)) = (&x.grelocs, &y.grelocs) else {
        return if x.grelocs.is_none() && y.grelocs.is_none() {
            Ok(None)
        } else {
            Err("position-independent at one base only".into())
        };
    };
    if gx != gy || x.code.len() != y.code.len() {
        let bi = x.bounds.iter().zip(&y.bounds).position(|(p, q)| p.0 != q.0);
        let bctx = bi.map(|i| (x.bounds[i.saturating_sub(1)], x.bounds[i], y.bounds[i]));
        let k = bi.map_or_else(
            || {
                x.code
                    .iter()
                    .zip(&y.code)
                    .position(|(p, q)| p != q)
                    .unwrap_or(0)
            },
            |i| x.bounds[i.saturating_sub(1)].0 as usize / 4 + 4,
        );
        let w = |c: &[u32]| c[k.saturating_sub(4)..(k + 16).min(c.len())].to_vec();
        return Err(format!(
            "shape differs: grelocs {gx:?} vs {gy:?}, {} vs {} words (bounds diverge {bctx:x?}, base {a:#x}); from word {k}: {:08x?} vs {:08x?}",
            x.code.len(),
            y.code.len(),
            w(&x.code),
            w(&y.code)
        ));
    }
    let mut moved = x.code.clone();
    for &w in gx {
        let v = a64::mov_imm_fixed48_value(&moved, w as usize).ok_or("not a 48-bit sequence")?;
        a64::set_mov_imm_fixed48(&mut moved, w as usize, v.wrapping_add(delta));
    }
    let mut masked = vec![false; moved.len()];
    for &(off, _) in &x.hrelocs {
        for k in 0..4 {
            masked[off as usize / 4 + k] = true;
        }
    }
    for (k, (p, q)) in moved.iter().zip(&y.code).enumerate() {
        if p != q && !masked[k] {
            return Err(format!(
                "word {k}: {p:08x} (moved) vs {q:08x} at the second base (an untagged guest address?)"
            ));
        }
    }
    let shift = |v: &[(u32, u64)]| {
        v.iter()
            .map(|&(h, g)| (h, g.wrapping_add(delta)))
            .collect::<Vec<_>>()
    };
    if shift(&x.bounds) != y.bounds {
        return Err("bounds differ".into());
    }
    let sx: Vec<_> = x
        .slots
        .iter()
        .map(|&(o, t, c)| (o, t.wrapping_add(delta), c))
        .collect();
    if x.hash != y.hash {
        return Err("code hash depends on the base".into());
    }
    if sx != y.slots || x.guest_lo + delta != y.guest_lo || x.guest_end + delta != y.guest_end {
        return Err("slots or extent differ".into());
    }
    Ok(Some(gx.len()))
}

/// Test hook: the cache file name of the PE image mapped at `base` (identity fields and the
/// header page's hash, no base: x86-tso-cache.md).
#[doc(hidden)]
pub fn tc_test_file_name(base: u64) -> Option<String> {
    tc::Images::default().of(base).map(|im| im.fid.file_name())
}

/// Test hook: forget the persistent cache's in-memory state (files read, images), as a new
/// process would start ([`tc`]).
#[doc(hidden)]
pub fn tc_test_reset() {
    tc::test_reset();
}

/// Test hook: is the persistent cache on for `jit` (it then tracks every translation's reads)?
#[doc(hidden)]
pub fn tc_test_on(jit: &Jit) -> bool {
    jit.tc_on
}

/// Test hook: the persistent cache's counters: (loaded | loads made at a link << 32, refused
/// by reason, compared in verify mode, differing).
#[doc(hidden)]
pub fn tc_test_counts() -> (u64, [u64; 7], u64, u64) {
    tc::test_counts()
}

/// Test hook: the persistent cache's files: (format-7 files opened, of them mapped, records
/// refused for their tag).
#[doc(hidden)]
pub fn tc_test_files() -> (u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        tc::OPENED.load(Relaxed),
        tc::MAPPED.load(Relaxed),
        tc::RECORD_MAC_REFUSED.load(Relaxed),
    )
}

/// Test hook: blocks loaded as successors of another, and slots pre-linked at load.
#[doc(hidden)]
pub fn tc_test_group() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (tc::GROUP_LOADED.load(Relaxed), tc::PRELINKS.load(Relaxed))
}

/// Test hook: override `tc::build_id()` on the current thread (simulates unrelated-crate rebuild).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tc_test_set_build_id(id: Option<[u8; 16]>) {
    tc::test_set_build_id(id);
}

/// Test hook: override `VMMATE_X86_TC_STABLEKEY` on the current thread.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tc_test_set_stable_key(on: Option<bool>) {
    tc::test_set_stable_key(on);
}

/// Test hook: compute the current translation-cache codegen key for `cfg`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tc_test_codegen_key(cfg: &Config) -> [u8; 16] {
    tc::codegen_key(cfg)
}

/// Test hook: write a signed `.hp` hot-function profile for the image at `base`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tc_test_write_hp(base: u64, rvas: &[u32]) -> bool {
    hotprof::test_write_hp(base, rvas)
}

/// Test hook: force `VMMATE_X86_TC_HOTPROF` on or off (`None`: env).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tc_test_hotprof_force(v: Option<bool>) {
    hotprof::test_force(v);
}

/// Test hook: the host code of the live block at `rip` (address, words).
#[doc(hidden)]
pub fn test_block_host(jit: &Jit, rip: u64) -> Option<(usize, Vec<u32>)> {
    let b = jit.blocks.get(&rip)?;
    // SAFETY: the block's code lies in the cache, mapped readable while `jit` lives.
    let w = unsafe { std::slice::from_raw_parts(b.host as *const u32, b.host_len / 4) };
    Some((b.host, w.to_vec()))
}

/// Test hook: where a guest fault at host `pc` of generated code goes instead of its
/// instruction ([`Jit::nan_rollback_at`] with no NaN: x87 runs' rollbacks and forward
/// deoptimizations), dropped blocks included.
#[doc(hidden)]
pub fn test_rollback_at(jit: &Jit, pc: usize) -> Option<usize> {
    jit.nan_rollback_at(pc, [0, 0])
}

/// Test hook: replace the code cache now (as when it fills up).
#[doc(hidden)]
pub fn replace_cache_now(j: &mut Jit) {
    j.replace_cache();
}

/// Test hook: [`Jit::churn`] (bytes, blocks dropped from the current cache by cause) and the
/// number of retired caches.
#[doc(hidden)]
pub fn churn_now(j: &Jit) -> ([(u64, u64); 4], usize) {
    (j.churn, j.retired.len())
}

/// Test hook: use up the current cache's patch arena, so no access can be back-patched.
#[doc(hidden)]
pub fn fill_patch_arena(j: &mut Jit) {
    while j.cache.push_patch(&[0; 3]).is_some() {}
}

/// Test hook: the drop a write to `[addr, addr+len)` makes ([`Jit::invalidate_written`]).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn invalidate_written_now(j: &mut Jit, addr: u64, len: u64) {
    j.invalidate_written(addr, len);
}

/// Test hook: [`Jit::again`] (bytes, blocks translated again since the last replacement at
/// an entry the cache before held).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn again_now(j: &Jit) -> (u64, u64) {
    j.again
}

/// Test hook ([`Config::cache_units`]): links that cross caches go through a veneer even
/// within reach.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn force_veneers(j: &mut Jit, on: bool) {
    j.force_veneers = on;
}

/// Test hook ([`Config::cache_units`]): the live caches' (base, end), current first, and the
/// number retired.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn units_now(j: &Jit) -> (Vec<(usize, usize)>, usize) {
    let live = std::iter::once(&j.cache)
        .chain(j.units.iter().rev().map(|u| &u.cache))
        .map(|c| (c.base, c.base + c.size))
        .collect();
    (live, j.retired.len())
}

/// Test hook: total `(boxes, bytes)` currently held across the active cache's,
/// older live units', and retired caches' interpreter-helper arenas.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn harena_now(j: &Jit) -> (usize, usize) {
    let arenas = std::iter::once(&j.harena)
        .chain(j.units.iter().map(|u| &u.harena))
        .chain(j.retired.iter().map(|r| &r.harena));
    let mut boxes = 0usize;
    let mut cap = 0usize;
    for a in arenas {
        boxes += a.len();
        cap += a.capacity();
    }
    let bytes = boxes * std::mem::size_of::<HInst>() + cap * std::mem::size_of::<Box<HInst>>();
    (boxes, bytes)
}

/// Test hook: guest instructions the statemap check made canonical at their start (each
/// block's eager retranslations, the first 1 Mi; xlatecost's histogram).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static EAGER_SEEN: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// Test hook ([`Config::fallsb_churn`]): the least host bytes made again after writes that
/// make the cache churning ([`FALLSB_FILL_MIN`] by default).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_fallsb_fill_min(j: &mut Jit, bytes: u64) {
    j.fallsb_fill_min = bytes;
}

/// Test hook ([`Config::fallsb_churn`]): whether a superblock may form at `rip` now.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn fallsb_quiet_now(j: &mut Jit, rip: u64) -> bool {
    let image = j.in_image(rip);
    j.fallsb_quiet(rip, image)
}

/// Test hook: the guest span `[lo, end)` of the block entered at `rip`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn block_span_now(j: &Jit, rip: u64) -> Option<(u64, u64)> {
    j.blocks.get(&rip).map(|b| (b.guest_lo, b.guest_end))
}

/// Test hook: the host code length of the block entered at `rip`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn block_host_len_now(j: &Jit, rip: u64) -> Option<usize> {
    j.blocks.get(&rip).map(|b| b.host_len)
}

/// Test hook: store the indirect-table entry `(guest, host)` as the indirect stub does.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn table_put_now(j: &mut Jit, guest: u64, host: usize) {
    // SAFETY: the entry of `guest` in our table.
    unsafe { table_store(j.table_slot(guest), guest, host as u64) };
}

/// Test hook: the indirect-table entry's host for `guest` (None: a miss).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn table_get_now(j: &Jit, guest: u64) -> Option<usize> {
    table_lookup(j.data, guest)
}

/// Test hook ([`Config::cache_reclaim`]): the next unlock looks for retired caches to unmap.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn reclaim_soon(j: &mut Jit) {
    j.reclaim_seen = (u64::MAX, 0);
}

/// Test hook ([`Config::cache_reclaim`]): called from [`Jit::reclaim`] at fixed points of the
/// parked-thread seqlock (`extern "C" fn(point: u32, cpu: *mut CpuState, ring: usize,
/// ring_lo: usize, ring_hi: usize)`): [`RECLAIM_AFTER_RESTING`] after the first `resting()`,
/// [`RECLAIM_AFTER_SCRUB`] after `ring_scrub` and before the `SeqCst` fence. 0: none.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static RECLAIM_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub const RECLAIM_AFTER_RESTING: u32 = 1;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub const RECLAIM_AFTER_SCRUB: u32 = 2;

#[cfg(feature = "test-hooks")]
fn reclaim_hook(point: u32, cpu: *mut crate::CpuState, ring: usize) {
    let f = RECLAIM_HOOK.load(std::sync::atomic::Ordering::Acquire);
    if f != 0 {
        let lo = ring.saturating_sub(ring_below());
        let hi = ring + data::RING_SIZE + 16;
        // SAFETY: installed by a test with this signature; `cpu` and `[lo, hi)` stay alive
        // while `QUIET_READERS` is held.
        let f: extern "C" fn(u32, *mut crate::CpuState, usize, usize, usize) =
            unsafe { std::mem::transmute(f) };
        f(point, cpu, ring, lo, hi);
    }
}

/// Test hook ([`Config::cache_reclaim`]): each live thread's return ring (the page below it,
/// its entries and the sentinel above its top) as (key, host) pairs, and the current cache's
/// indirect stub.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn rings_now(j: &Jit) -> (Vec<Vec<(u64, u64)>>, usize) {
    use std::sync::atomic::Ordering;
    QUIET_READERS.fetch_add(1, Ordering::SeqCst);
    let rings = j
        .quiet
        .iter()
        .map(|q| q.ring.load(Ordering::SeqCst))
        .filter(|&r| r != 0)
        .map(|r| {
            (r - ring_below()..=r + data::RING_SIZE)
                .step_by(16)
                .map(|p| {
                    let p = p as *const u64;
                    // SAFETY: a live ring (inside QUIET_READERS): an entry, one of the page
                    // below it or the sentinel.
                    unsafe { (p.read_volatile(), p.add(1).read_volatile()) }
                })
                .collect()
        })
        .collect();
    QUIET_READERS.fetch_sub(1, Ordering::SeqCst);
    (rings, j.stubs.indirect)
}

/// Test hook ([`Config::cache_reclaim`]): a thread that stays in generated code it entered
/// at `epoch`, until this is dropped.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub struct QuietHold(
    #[allow(
        dead_code,
        reason = "held, never read: the thread leaves when it is dropped"
    )]
    std::sync::Arc<Quiet>,
);

/// Test hook: see [`QuietHold`].
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn quiet_hold(j: &mut Jit, epoch: u64) -> QuietHold {
    let q = std::sync::Arc::new(Quiet {
        epoch: std::sync::atomic::AtomicU64::new(epoch),
        cpu: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
        ring: std::sync::atomic::AtomicUsize::new(0),
        floor: std::sync::atomic::AtomicU64::new(QUIET_OUT),
    });
    j.quiet.push(q.clone());
    QuietHold(q)
}

/// Test hook (XPERF-T2I386's off check): the words of the block at `rip` as a fresh translator
/// with `cfg` translates it, unplaced (as code for address 0); None when it cannot.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn block_words(cfg: Config, rip: u64) -> Option<Vec<u32>> {
    let mut j = Jit::new(cfg);
    translate::translate(&mut j, rip).ok().map(|o| o.code)
}

/// Test hook: like [`block_words`], also returning the number of hot body words before
/// `Out::fin` (excluding cold stubs/exits appended by `Tr::finish`).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn block_words_fin(cfg: Config, rip: u64) -> Option<(Vec<u32>, usize)> {
    let mut j = Jit::new(cfg);
    translate::translate(&mut j, rip)
        .ok()
        .map(|o| (o.code, o.fin as usize / 4))
}

/// Word count of the shared `Stubs::carrier_dyn` stub (test hook for `tests/carrier_dyn`).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn carrier_dyn_stub_words() -> usize {
    let mut a = a64::Asm::new();
    translate::carrier_dyn_stub(&mut a);
    a.code.len()
}

/// Test hook: [`block_words`] with the 16-bit immediates of every host value the block embeds
/// (`HostRel`: a helper instruction's heap address, a stub, a data slot) zeroed, so two
/// translations compare equal wherever those values were allocated or mapped.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn block_words_pi(cfg: Config, rip: u64) -> Option<Vec<u32>> {
    let mut j = Jit::new(cfg);
    translate::translate(&mut j, rip).ok().map(|mut o| {
        for &(at, _) in &o.hrelocs {
            for w in o.code.iter_mut().skip(at as usize / 4).take(4) {
                // (MOVZ and MOVK, either size: Asm::mov_imm_fixed's words)
                if *w & 0x7f80_0000 == 0x5280_0000 || *w & 0x7f80_0000 == 0x7280_0000 {
                    *w &= !(0xffff << 5);
                }
            }
        }
        o.code
    })
}

/// Test hook (HOT-TIER stage B's off check): [`block_words`] for a translator that takes tier-2
/// heads (as a staging one: no write tracking needed), the block at `rip` translated as a
/// direct CALL's target when `call`; with whether it holds a function counter.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn t2f_block_words(cfg: Config, rip: u64, call: bool) -> Option<(Vec<u32>, bool)> {
    let mut j = Jit::new(cfg);
    j.stage_t2 = true;
    j.t2f_call = call;
    translate::translate(&mut j, rip).ok().map(|o| {
        let counted = o
            .hrelocs
            .iter()
            .any(|r| matches!(r.1, translate::HostRel::T2Count(_)));
        (o.code, counted)
    })
}

/// Test hook: translate and place the block at `rip` now, as a lookup that misses does.
#[doc(hidden)]
pub fn compile_now(j: &mut Jit, rip: u64) -> bool {
    j.compile(rip).is_ok()
}

/// Test hook: `j`'s data area (its lookup table), for [`table_at`].
#[doc(hidden)]
pub fn data_area(j: &Jit) -> usize {
    j.data as usize
}

/// Test hook: the lookup table's host code for `rip` in the data area `data`, read without
/// the lock as the run loop's lock-free re-entry reads it (None: a miss).
#[doc(hidden)]
pub fn table_at(data: usize, rip: u64) -> Option<usize> {
    table_lookup(data as *mut u8, rip)
}

/// Test hook: the current cache's ec_call stub (the host code of the table's ARM64EC entries).
#[doc(hidden)]
pub fn ec_call_now(j: &Jit) -> usize {
    j.stubs.ec_call
}

/// Test hook: the current cache's block range, as the lock-free re-entry checks it.
#[doc(hidden)]
pub fn code_range_now(j: &Jit) -> (usize, usize) {
    j.code_range()
}

/// Test hook: `th`'s lock-free re-entry lookup of `rip` (None: it takes the lock).
#[doc(hidden)]
pub fn lock_free_hit(th: &JitThread, rip: u64) -> Option<usize> {
    th.lock_free_find(rip).ok().map(|(_, host, _)| host)
}

/// Test hook ([`Config::lockfree_hits`]): `th`'s lock-free re-entry outcomes not yet added to
/// LOCKPROF (all of them unless `VMMATE_X86_LOCKPROF=1`), by [`lockprof`]'s `LF_*` index:
/// table hits, index hits, relook, no entry, epoch, miss, deferred links, try-lock links,
/// index hits put back into the table, and put-backs queued.
#[doc(hidden)]
pub fn lockfree_counts(th: &JitThread) -> [u64; lockprof::LF_N] {
    th.lf
}

/// Test hook: store the lookup table entry `rip` -> `host` in the data area `data`, as the
/// indirect stub does.
///
/// # Safety
/// `data` is a live Jit's data area ([`data_area`]), and no thread may enter `host` unless it is
/// code.
#[doc(hidden)]
pub unsafe fn table_put(data: usize, rip: u64, host: usize) {
    // SAFETY: an entry of that table (the caller's contract).
    unsafe {
        table_store(
            (data as *mut u8).add(data::TABLE as usize + table_hash(rip) * 16) as *mut u64,
            rip,
            host as u64,
        )
    };
}

fn jit_held_enter() {
    if let Some(b) = block() {
        b.jit_held.set(b.jit_held.get() + 1);
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn jit_held_leave() {
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    if let Some(b) = block() {
        let d = b.jit_held.get();
        if d != 0 {
            b.jit_held.set(d - 1);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn lock_enter() {
    // (the smc and fault handlers' lock test relies on it: a lock holder is ready, except on a
    // thread whose block cannot be made, ready_block: nothing is deferred there, the handlers
    // run their signals at once as before)
    if let Some(b) = block().or_else(ready_block) {
        b.lock_depth.set(b.lock_depth.get() + 1);
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// [`lock_enter`] on a thread that is not ready yet: its thread-locals and block are made here,
/// with signals blocked (never in a signal handler: every handler path that locks is a thread
/// the fault registry knows, which ran `Jit::run`). None when no block can be had: no key
/// (READY_KEY 0), `pthread_setspecific` failed, or the thread's block was already freed by the
/// key's destructor at its exit ([`BLOCK_GONE`]: a later thread-local destructor that locks).
#[cold]
#[inline(never)]
fn ready_block() -> Option<&'static ThreadBlock> {
    make_signals_ready(|| {});
    block()
}

fn lock_leave() {
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    // (depth 0: this lock_enter found no block, ready_block, and a nested one made it since;
    // nothing of this level was deferred)
    let Some(b) = block().filter(|b| b.lock_depth.get() != 0) else {
        return;
    };
    let depth = b.lock_depth.get() - 1;
    b.lock_depth.set(depth);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    if depth == 0 {
        let pending = b.deferred.replace(0);
        for sig in [libc::SIGUSR1, libc::SIGQUIT] {
            if pending & 1 << sig != 0 {
                // SAFETY: re-raise to ourselves, now that the lock is free.
                unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
            }
        }
    }
}

/// Defers SIGUSR1 and SIGQUIT as [`SharedJit::lock`] does, for other emulator work that
/// allocates or takes locks of its own (thread set-up and tear-down): a thread ended there by
/// an exiting process (which parks it for good) must not keep the allocator's or the thread
/// list's lock from the thread that runs the exit.
pub struct DeferSignals(());

impl DeferSignals {
    pub fn new() -> Self {
        lock_enter();
        DeferSignals(())
    }
}

impl Default for DeferSignals {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeferSignals {
    fn drop(&mut self) {
        lock_leave();
    }
}

/// From a signal handler: true when this thread holds the translation-cache lock; the signal
/// is then recorded and raised again when the lock is released (the handler returns at once).
pub fn defer_signal(sig: libc::c_int) -> bool {
    // (a thread that is not ready holds no lock of ours)
    let Some(b) = block().filter(|b| b.lock_depth.get() != 0) else {
        return false;
    };
    b.deferred.set(b.deferred.get() | 1 << sig);
    true
}

/// [`SharedJit::lock`]'s guard: unlocks, then unblocks the suspend signal.
pub struct JitGuard<'a> {
    jit: &'a mut Jit,
    /// std's guard with `SharedJit::spin` 0 (none: the unfair lock is held); it also keeps
    /// the guard on its thread (not Send), as both locks need.
    pth: Option<std::sync::MutexGuard<'a, ()>>,
    shared: &'a SharedJit,
    prof: lockprof::Hold,
}

impl std::ops::Deref for JitGuard<'_> {
    type Target = Jit;
    fn deref(&self) -> &Jit {
        self.jit
    }
}

impl std::ops::DerefMut for JitGuard<'_> {
    fn deref_mut(&mut self) -> &mut Jit {
        self.jit
    }
}

impl Drop for JitGuard<'_> {
    fn drop(&mut self) {
        let s = self.shared;
        if self.jit.cfg.stale_scan {
            let live = std::iter::once(&self.jit.cache)
                .chain(self.jit.units.iter().rev().map(|u| &u.cache))
                .map(|c| (c.base, c.size))
                .chain(std::iter::repeat((0, 0)));
            for (slot, (base, size)) in s.cache_now.iter().zip(live) {
                slot.0.store(base, std::sync::atomic::Ordering::Relaxed);
                slot.1.store(size, std::sync::atomic::Ordering::Relaxed);
            }
        }
        s.epoch
            .store(self.jit.epoch, std::sync::atomic::Ordering::Release);
        let mut drop_harena = std::mem::take(&mut self.jit.pending_drop);
        if self.jit.cfg.cache_reclaim && !self.jit.retired.is_empty() {
            // (the epoch's store before each thread's Quiet is read: QuietRun::enter; still
            // held, so no flush_may_matter check overlaps it)
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            // (a cache whose threads all passed its epoch had its ARM64EC entries emptied and
            // waits for one more epoch: published here, and looked at again at once, which
            // frees it when no thread can have taken a late entry into it; at most one more
            // round, for a late entry found at the second scan)
            let mut moved = false;
            for _ in 0..2 {
                if !self.jit.reclaim(&mut drop_harena) {
                    break;
                }
                moved = true;
                s.epoch
                    .store(self.jit.epoch, std::sync::atomic::Ordering::Release);
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }
            if moved {
                // every thread looks up again past the new epoch
                fault::kick_all_running();
            }
        }
        s.flush_slow.store(
            !self.jit.alias.is_empty() || !self.jit.ec_pending.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        s.held.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        lockprof::released(self.prof.take());
        match self.pth.take() {
            Some(g) => drop(g),
            None => unfair::unlock(s.unfair.get()),
        }
        jit_held_leave();
        // Free reclaimed helper-instruction arenas outside the translation lock, while
        // SIGUSR1/SIGQUIT are still deferred (before lock_leave), so an exiting or suspending
        // thread cannot be parked while holding libmalloc's lock.
        drop(drop_harena);
        lock_leave();
    }
}

impl Drop for SharedJit {
    fn drop(&mut self) {
        fault::forget(self);
        // before anything is freed (after the fault-routing slots, which the smc handler does
        // not use): a write fault handler may still be using this translator through the smc
        // registry (it goes through the mutex only); this waits until none is
        if let Some(o) = self.smc {
            smc::forget_owner(o);
        }
    }
}

/// A thread's handle on a [`SharedJit`]: its own return-prediction ring.
pub struct JitThread {
    shared: std::sync::Arc<SharedJit>,
    ring_map: *mut u8,
    ring: usize,
    /// The cursor every [`JitThread::run`] starts at: the ring's bottom, or its empty top
    /// under `Config::dispatch2` (`ring_layout`).
    ring_entry: usize,
    /// [`Config::ring_keep`]: a run may start where the last one left the ring
    /// ([`JitThread::ring_start`]).
    ring_keep: bool,
    epoch: u64,
    /// The cache this thread last looked up in, as of `epoch`, for the lock-free re-entry
    /// path.
    entry: Option<Entry>,
    /// A request was taken (a kick, a cross mark, a suspend): the next lookup takes the lock,
    /// which forgets the return ring's predictions when translations were dropped. The
    /// lock-free re-entry checks only the epoch published at unlock: a thread kicked while
    /// the dropping thread still held the lock (a replace inside compile_inner, which then
    /// places new blocks) found one of those, and its next RET followed the old ring into
    /// retired code, with its kick spent (FLK2).
    relook: bool,
    /// Dispatcher exits not yet added to the shared stats (counted without the lock).
    exits: u64,
    /// The address of the last stale exit (SMC_STALE) and how many in a row were there.
    stale: (u64, u32),
    /// The same for drains of writes by threads that are not ours ([`smc::drain_foreign`]).
    foreign: (u64, u32),
    /// The host page of the last foreign step and how many more instructions in it run in the
    /// interpreter ([`FOREIGN_BURST`]).
    burst: (u64, u32),
    /// The exit address this thread last left the emulator at, and the translation epoch it
    /// was looked up in: WoW64 system calls all leave at the same address (the BOP), which
    /// the run loop then recognises without the lock (exit addresses are never removed; an
    /// epoch change, e.g. a DLL unload changing the native-code map, forgets it).
    last_exit: (u64, u64),
    /// This thread's single-step scratch block: (cache key, address).
    scratch: Option<(usize, usize)>,
    /// [`Config::cache_reclaim`]: what [`Jit::reclaim`] reads of this thread.
    quiet: Option<std::sync::Arc<Quiet>>,
    /// [`Config::stale_scan`]: this thread's slot for its last dispatch ([`stalescan`]).
    scan_slot: Option<usize>,
    /// The interpreter-helper instruction of this thread's single-step blocks.
    step_hinst: Option<Box<HInst>>,
    /// The last cache precheck ([`Step::Load`]), for the lookup that follows it.
    tc_pre: Pre,
    /// STAGE-MISS ([`stage`]): the live Jit's staging view as of this thread's last lookup
    /// (None: misses are not staged), and a miss it staged: (rip, its record or translation;
    /// None: it made neither), for its next lookup or link.
    stage_view: Option<stage::View>,
    staged: Option<(u64, Option<stage::Staged>)>,
    /// [`Config::prelock`]: per-thread prelock group in flight for the current miss.
    prelock: prelock::Group,
    /// This thread's debug registers (hardware breakpoints): while DR7 enables any, the run
    /// loop takes the single-step path and checks them around each instruction. Shared with
    /// the host's context loads (a suspension's delivery runs while `run` holds `&mut self`),
    /// so read through atomics at every dispatch ([`crate::state::DebugCell`]).
    pub dbg: std::sync::Arc<crate::state::DebugCell>,
    /// `Config::fp_exceptions` as [`CpuState::fpx`] takes it at every [`JitThread::run`].
    fpx: u8,
    /// `Config::afp`: DAZ alone runs in generated code (FPCR.FIZ).
    afp: bool,
    /// `Config::simd_lower` as [`CpuState::simdl`] takes it at every [`JitThread::run`].
    simdl: u8,
    /// [`Config::lockfree_hits`]: the Jit's hit index as of [`JitThread::entry`] (null: off).
    hits: *const hitindex::HitIndex,
    /// Link exits deferred while the lock was busy: (slot, target, epoch, the guest registers at
    /// the exit), the first `ndefer` ([`JitThread::link_exit`]).
    deferred: [(usize, u64, u64, [u64; 16]); DEFER_MAX],
    ndefer: usize,
    /// Index hits not yet put back into the table (the lock was busy), the first `nputback`
    /// ([`JitThread::put_back`]).
    putback: [(u64, usize); PUTBACK_MAX],
    nputback: usize,
    /// Per-thread 4096-bit miss bitmap (1 bit per `data::IC_DEOPT` slot, zero aliasing) for
    /// `Config::ic_callinl_deopt` leaky-bucket hit decay; pointer passed to `enter()` and held
    /// in `[SP, #FRAME_IC_MISS]`.
    ic_miss: Box<[u32; data::IC_DEOPT_SLOTS as usize / 32]>,
    /// The lock-free re-entry's outcomes not yet added to LOCKPROF ([`lockprof::LF_N`]).
    lf: [u64; lockprof::LF_N],
    /// A function profile's invocation suspended at a call-out (Config::t2func_callout,
    /// tier2/func.rs): tier 1 runs the callee, and its return to the CALL's return address
    /// resumes the profile ([`T2F_RESUME`], or the run loop arriving there).
    t2f_susp: Option<Box<tier2::func::Susp>>,
}

/// [`Config::lockfree_hits`]: link exits a thread defers in a row before it waits for the lock.
const DEFER_MAX: usize = 8;
/// [`JitThread::put_back`]'s queue.
const PUTBACK_MAX: usize = 8;

/// The links a thread deferred ([`JitThread::link_exit`]), made now under the lock, each with
/// the registers of its own exit (the translation's prediction). One whose code was dropped
/// since (its epoch moved) is skipped. A tier-2 want a replay makes is taken back
/// ([`Jit::t2_unask`]): the thread is not at that head now, so nothing would profile it, and the
/// head's next live exit asks again.
/// Index hits a thread queued while the lock was busy ([`JitThread::put_back`]), into the
/// table at its next lock take.
fn replay_put_backs(j: &mut Jit, q: &[(u64, usize)]) {
    for &(rip, host) in q {
        j.table_put_back(rip, host);
    }
}

fn replay_links(j: &mut Jit, deferred: &[(usize, u64, u64, [u64; 16])]) {
    for (slot, target, epoch, gpr) in deferred {
        if *epoch != j.epoch {
            continue;
        }
        j.link(*slot, *target, *epoch, gpr);
        if let Some(want) = j.t2_take() {
            j.t2_unask(want);
        }
    }
}

/// What the lock-free re-entry path needs of the cache current at [`JitThread::epoch`], taken
/// under the lock together with that epoch. 128-byte aligned (the niche of `data` keeps the
/// Option at 128 bytes): one cache line of Apple Silicon's, private to its thread, so the
/// line is never shared with a neighbouring JitThread's fields (`exits` is written on every
/// dispatch).
#[derive(Clone, Copy)]
#[repr(C, align(128))]
struct Entry {
    enter: usize,
    data: std::ptr::NonNull<u8>,
    resume: usize,
    ec_call: usize,
    /// [`Jit::code_ranges`]: where the live caches' blocks can be (unused ones empty).
    code: [(usize, usize); MAX_UNITS],
}

const _: () = assert!(std::mem::size_of::<Option<Entry>>() == 128);

// SAFETY: the ring mapping is owned by this handle.
unsafe impl Send for JitThread {}

impl JitThread {
    pub fn new(shared: std::sync::Arc<SharedJit>) -> Self {
        let (m, ring) = ring_map();
        // SAFETY: the fresh ring of this new handle.
        unsafe { ring_reset(ring, shared.lock().stubs.indirect) };
        let ring_entry = ring
            + if shared.lock().cfg.dispatch2 {
                data::RING_SIZE
            } else {
                0
            };
        let scan_slot = shared
            .lock()
            .cfg
            .stale_scan
            .then(stalescan::claim)
            .flatten();
        let (fpx, simdl, afp, ring_keep) = {
            let s = shared.lock();
            (
                s.cfg.fp_exceptions as u8,
                s.cfg.simd_lower as u8,
                s.cfg.afp,
                s.cfg.ring_keep,
            )
        };
        let quiet = {
            let mut j = shared.lock();
            j.cfg.cache_reclaim.then(|| {
                let q = std::sync::Arc::new(Quiet {
                    epoch: std::sync::atomic::AtomicU64::new(QUIET_OUT),
                    cpu: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                    ring: std::sync::atomic::AtomicUsize::new(ring),
                    floor: std::sync::atomic::AtomicU64::new(QUIET_OUT),
                });
                j.quiet.push(q.clone());
                q
            })
        };
        JitThread {
            fpx,
            simdl,
            afp,
            shared,
            ring_map: m as *mut u8,
            ring,
            ring_entry,
            ring_keep,
            epoch: 0,
            entry: None,
            relook: false,
            exits: 0,
            stale: (0, 0),
            foreign: (0, 0),
            burst: (0, 0),
            last_exit: (u64::MAX, 0),
            scratch: None,
            quiet,
            scan_slot,
            step_hinst: None,
            tc_pre: None,
            stage_view: None,
            staged: None,
            prelock: prelock::Group::default(),
            dbg: Default::default(),
            hits: std::ptr::null(),
            deferred: [(0, 0, 0, [0; 16]); DEFER_MAX],
            ndefer: 0,
            putback: [(0, 0); PUTBACK_MAX],
            nputback: 0,
            ic_miss: Box::new([0; data::IC_DEOPT_SLOTS as usize / 32]),
            lf: [0; lockprof::LF_N],
            t2f_susp: None,
        }
    }

    pub fn shared(&self) -> &std::sync::Arc<SharedJit> {
        &self.shared
    }

    /// The lock-free re-entry's lookup of `rip` (see [`Self::run`]): the table's host code
    /// with the entry it may be entered under, or None to take the lock. A hit counts only
    /// inside the block range of the entry's cache, which is the cache current at the epoch
    /// checked here (both taken in one hold of the lock, and the epoch published at the
    /// unlock): a retired indirect stub that loaded the old EcCall before a replacement can
    /// store its entry after the table's clear. The range also refuses the
    /// EcCall slot's value, the current ec_call, which lies in the stubs before it, so the path
    /// reads no shared line but the table's; the compare with the entry's own ec_call stays
    /// (free on this thread's line).
    ///
    /// [`Config::lockfree_hits`]: a table miss (or a slot holding what the entry may not enter)
    /// asks the Jit's hit index, whose host passes the same checks, and then the published
    /// epoch again (a drop that finished meanwhile: the lock).
    fn lock_free_hit(&mut self, rip: u64) -> Option<(Entry, usize)> {
        match self.lock_free_find(rip) {
            Ok((e, host, via)) => {
                self.lf[via] += 1;
                if via == lockprof::LF_INDEX {
                    self.put_back(rip, host);
                }
                Some((e, host))
            }
            Err(why) => {
                self.lf[why] += 1;
                None
            }
        }
    }

    /// An index hit's block back into the direct-mapped table, as the locked lookup puts a
    /// block it finds (`Jit::lookup`): without it, a hot target whose slot another block took
    /// missed the table at every indirect jump and ring miss, and each came back here through
    /// the dispatcher (one i386 game: 1.4-1.7 M exits a second, about 6 % of its main thread).
    /// Under a try-lock; while the lock is busy, queued for this thread's next lock
    /// take (at most [`PUTBACK_MAX`]; past that dropped: its next index hit asks again).
    fn put_back(&mut self, rip: u64, host: usize) {
        match self.shared.try_lock() {
            Some(mut j) => {
                replay_put_backs(&mut j, &self.putback[..self.nputback]);
                self.nputback = 0;
                j.table_put_back(rip, host);
                self.lf[lockprof::LF_PUTBACK] += 1;
            }
            None if self.nputback < PUTBACK_MAX => {
                self.putback[self.nputback] = (rip, host);
                self.nputback += 1;
                self.lf[lockprof::LF_PUTBACK_QUEUED] += 1;
            }
            None => {}
        }
    }

    /// The cursor a run starts at: the empty ring's ([`JitThread::ring_entry`]), or under
    /// [`Config::ring_keep`] `cur`, the cursor the last run left, past its top entry when that
    /// entry predicts `rip` (the host ran the RET it was pushed for). Safe whatever the entries
    /// hold: `cur` must lie in this thread's own ring (a state run by another thread handle, or
    /// never run, has another cursor or 0), every pop compares the entry's guest address with
    /// the target, and the entries' host continuations are of `self.epoch`, which must still be
    /// the published one: no cache was retired since (a retirement moves the epoch), and none
    /// retired from now on is freed while this run's [`QuietRun`], entered before this, holds
    /// `self.epoch` (its SeqCst store and fence, then this load). Checked here because the
    /// single-step path (the trap flag, debug registers, `step_once`) enters generated code
    /// under the lock without the locked lookup's ring reset.
    fn ring_start(&self, cur: usize, rip: u64) -> usize {
        let top = self.ring + data::RING_SIZE;
        if !self.ring_keep || cur < self.ring || cur >= top || !cur.is_multiple_of(16) {
            return self.ring_entry;
        }
        if self.shared.epoch.load(std::sync::atomic::Ordering::SeqCst) != self.epoch {
            return self.ring_entry;
        }
        // SAFETY: an entry of this thread's own ring (in [ring, top), 16-byte aligned), which
        // only this thread's generated code and ring_reset write, and neither runs now.
        if rip == 0 || unsafe { *(cur as *const u64) } != rip {
            return self.ring_entry;
        }
        RING_KEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.ring_entry == top {
            // Config::dispatch2: the cursor grows toward the empty top (ring_layout)
            cur + 16
        } else {
            // the cursor wraps inside the ring (Tr::ring_pop's BFI)
            self.ring + (cur + 16 - self.ring) % data::RING_SIZE
        }
    }

    /// [`Self::lock_free_hit`] without its count: the entry, host and how it was found
    /// ([`lockprof::LF_TABLE`], [`lockprof::LF_INDEX`]), or why not.
    fn lock_free_find(&self, rip: u64) -> Result<(Entry, usize, usize), usize> {
        use std::sync::atomic::Ordering::Acquire;
        if self.relook {
            return Err(lockprof::LF_RELOOK);
        }
        let e = self.entry.ok_or(lockprof::LF_NO_ENTRY)?;
        if self.shared.epoch.load(Acquire) != self.epoch {
            return Err(lockprof::LF_EPOCH);
        }
        debug_assert!(e.ec_call < e.code[0].0);
        let ok = |h: usize| h != e.ec_call && e.code.iter().any(|&(lo, hi)| h >= lo && h < hi);
        if let Some(h) = table_lookup(e.data.as_ptr(), rip).filter(|&h| ok(h)) {
            return Ok((e, h, lockprof::LF_TABLE));
        }
        if self.hits.is_null() {
            return Err(lockprof::LF_MISS);
        }
        // SAFETY: the Jit's index (boxed for the Jit's life), which outlives this thread's
        // Arc of the SharedJit.
        let h = unsafe { &*self.hits }
            .get(rip)
            .filter(|&h| ok(h))
            .ok_or(lockprof::LF_MISS)?;
        if self.shared.epoch.load(Acquire) != self.epoch {
            return Err(lockprof::LF_EPOCH);
        }
        Ok((e, h, lockprof::LF_INDEX))
    }

    /// An exit through the unlinked slot `slot` of code entered at `epoch` (EXIT_LINK), to
    /// `cpu.rip`: linked under the lock, after the links this thread deferred.
    /// [`Config::lockfree_hits`]: while the lock is busy, a target the lock-free path finds is
    /// not waited for: the link is deferred (at most [`DEFER_MAX`] in a row) and the thread goes
    /// on into the target; its next lock take replays the deferred links through [`Jit::link`],
    /// so every exit's tier-up heat, back-edge check and inline-cache try still counts, a few
    /// exits late (a link whose code was dropped since is refused by its epoch).
    ///
    /// # Safety
    /// As [`Self::run`]: guest code at `cpu.rip` is mapped.
    unsafe fn link_exit(&mut self, cpu: &mut CpuState, slot: usize, epoch: u64) -> Option<Exit> {
        let _s = lockprof::Site::new(lockprof::LINK);
        let lf = !self.hits.is_null();
        let found = lf
            && (self.ndefer < DEFER_MAX || self.stage_view.is_some())
            && self.lock_free_find(cpu.rip).is_ok();
        let mut j = if found && self.ndefer < DEFER_MAX {
            match self.shared.try_lock() {
                Some(j) => {
                    self.lf[lockprof::LF_TRY_TAKES] += 1;
                    j
                }
                None => {
                    self.deferred[self.ndefer] = (slot, cpu.rip, epoch, cpu.gpr);
                    self.ndefer += 1;
                    self.lf[lockprof::LF_DEFERRED] += 1;
                    return None;
                }
            }
        } else if let Some(v) = self.stage_view.filter(|_| lf && !found) {
            // a target to translate: outside the lock when it is busy ([`stage`])
            match self.shared.try_lock().filter(|_| !v.always) {
                Some(j) => j,
                None => {
                    let t = {
                        let _d = DeferSignals::new();
                        stage::take(&self.shared, &v, cpu.rip, None)
                            .and_then(|st| stage::run(&self.shared, st, &v, cpu.rip))
                    };
                    self.staged = Some((cpu.rip, t));
                    self.shared.lock()
                }
            }
        } else {
            self.shared.lock()
        };
        replay_links(&mut j, &self.deferred[..self.ndefer]);
        self.ndefer = 0;
        replay_put_backs(&mut j, &self.putback[..self.nputback]);
        self.nputback = 0;
        if lockprof::on() {
            lockprof::lf_flush(&mut self.lf);
        }
        if let Some((r, t)) = self.staged.take() {
            j.stage_ticket = t.map(|t| (r, t));
        }
        j.link(slot, cpu.rip, epoch, &cpu.gpr);
        self.stage_view = j.stage_view();
        if let Some((r, t)) = j.stage_ticket.take() {
            // (not taken by the link: an inline-cache slot, a tier-2 ask, an exit, a hot or a
            // present target): the lookup that follows takes it
            self.staged = Some((r, Some(t)));
        }
        let want = j.t2_take()?;
        drop(j);
        // SAFETY: this fn's contract
        unsafe { self.t2_tier_up(cpu, want) }
    }

    /// A guarded inlined `CallInd` site's miss countdown reached zero (`IC_DEOPT`): drop and
    /// recompile its caller block with the site refused for future inlining, then continue at
    /// `cpu.rip` (the missed callee target).
    fn ic_deopt(&mut self, slot: u32) {
        let mut j = self.shared.lock();
        replay_links(&mut j, &self.deferred[..self.ndefer]);
        self.ndefer = 0;
        replay_put_backs(&mut j, &self.putback[..self.nputback]);
        self.nputback = 0;
        j.ic_callinl_deopt(slot);
    }

    /// After an instruction ran on the single-step path: a data breakpoint it hit and the trap
    /// flag make a #DB trap (DR6.Bn / DR6.BS; RIP past the instruction; TF cleared, as Windows
    /// reports it); else None (go on).
    fn dbg_after(
        &self,
        cpu: &mut CpuState,
        acc: Option<([crate::state::Access; 4], usize)>,
        tf: bool,
    ) -> Option<Exit> {
        interp::dbg_trap(&self.dbg, cpu, acc, tf).then_some(Exit::Fault(Fault::SingleStep))
    }

    /// Strip [`EXIT_LINK_DEAD`] / [`EXIT_CODE_DEAD`] from an exit return value and mark
    /// `cpu.flags` [`crate::flags::MATERIALIZED`] when set.
    #[inline]
    fn clean_exit_flags(cpu: &mut CpuState, r: u64) -> u64 {
        let bit = if r & 3 == EXIT_LINK {
            EXIT_LINK_DEAD
        } else {
            EXIT_CODE_DEAD
        };
        if r & bit != 0 {
            cpu.flags.op = crate::flags::MATERIALIZED;
            r & !bit
        } else {
            r
        }
    }

    /// If generated code may have left a torn record or uninitialized carrier
    /// ([`Config::may_tear`]) and arithmetic flags are statically dead entering `cpu.rip`, reset
    /// `cpu.flags.op = MATERIALIZED` in Rust. Covers `FP_STEP` / `SMC_STEP` signal
    /// redirects, `SMC_STALE` on SMC-retried blocks, and `SAFE_POINT` / `CROSS_POINT` on blocks
    /// that could not bake `EXIT_CODE_DEAD` (`smc_retries > 0`).
    fn clean_if_dead(&self, cpu: &mut CpuState) {
        if !self.shared.may_tear || cpu.flags.op == crate::flags::MATERIALIZED {
            return;
        }
        if self.shared.lock().live_in_readonly(cpu.rip, 2) == 0 {
            cpu.flags.op = crate::flags::MATERIALIZED;
        }
    }

    /// Run guest code until an exit address or a fault.
    ///
    /// # Safety
    /// See [`crate::Emulator::run`].
    pub unsafe fn run(&mut self, cpu: &mut CpuState) -> Exit {
        cpu.fpx = self.fpx;
        cpu.simdl = self.simdl;
        // i386 guests' GPRs are zero-extended (context loads, native results), which the
        // generated addressing relies on (`Tr::mem_addr32`)
        debug_assert!(
            cpu.bits32 != 1 || cpu.gpr[..8].iter().all(|&r| r >> 32 == 0),
            "i386 guest register with upper bits: {:x?}",
            &cpu.gpr[..8]
        );
        // generated code never runs inside a cache write window (W^X writable)
        debug_assert_eq!(cache::write_depth(), 0);
        // EFLAGS.RF only suppresses an execute breakpoint for one instruction: without
        // breakpoints that instruction is the first one here, so it ends now
        if !self.dbg.active() {
            cpu.flags.rflags &= !crate::state::RF;
        }
        fault::note_running(std::sync::Arc::as_ptr(&self.shared), cpu);
        let _quiet = self
            .quiet
            .as_ref()
            .map(|q| QuietRun::enter(std::sync::Arc::as_ptr(q), self.epoch, cpu));
        cpu.jit_ring = self.ring_start(cpu.jit_ring as usize, cpu.rip) as u64;
        // the instruction at cpu.rip wrote to its own block's code (fault.rs `smc_fault`): run
        // it alone, as a one-instruction block, before translating there again
        let mut step_once = false;
        // the instruction at cpu.rip runs in the interpreter ([`FP_STEP`])
        let mut interp_once = false;
        // the same, checked first: writes by a thread that is not ours keep kicking this one
        // out of the code there before it runs (smc.rs module docs, [`smc::FOREIGN_STEPS`])
        let mut foreign_step = false;
        let parks = crate::mem::split_lock_exact();
        loop {
            if parks {
                // (Config::split_lock_exact: another thread's split locked operation holds the
                // others here, at an instruction boundary, after its kick)
                crate::mem::park();
            }
            if deferred::pending() {
                // ranges another process's memory changes left (deferred.rs); threads looping
                // in dropped code are kicked out after the unlock
                let (dropped, covered) = {
                    let _s = lockprof::Site::new(lockprof::DRAIN);
                    let mut j = self.shared.lock();
                    deferred::drain_counted(&mut j)
                };
                if dropped {
                    deferred::kick_all();
                }
                // K5.9: applied and every thread out of the code they dropped
                if let Some(c) = covered {
                    codeword::settled(c);
                }
            }
            if let Some(me) = self.shared.smc
                && smc::cross_pending(me)
            {
                // code the other translator of the process stopped tracking in pages this one
                // has code in too (smc.rs, x86-emulator.md 10.35)
                let dropped = {
                    let _s = lockprof::Site::new(lockprof::DRAIN);
                    self.shared.lock().smc_cross_drain()
                };
                if dropped {
                    deferred::kick_all();
                }
            }
            let requested = cpu.pending_byte(0) != 0;
            #[cfg(feature = "test-hooks")]
            {
                let h = if AFTER_REQUEST_READ.load(std::sync::atomic::Ordering::Relaxed) != 0 {
                    AFTER_REQUEST_READ.swap(0, std::sync::atomic::Ordering::SeqCst)
                } else {
                    0
                };
                if h != 0 {
                    // SAFETY: stored by a test with this signature.
                    let h: extern "C" fn(*mut CpuState) = unsafe { std::mem::transmute(h) };
                    h(&raw mut *cpu);
                }
            }
            if requested {
                // (a kick may have merged into a cross mark, or found a suspend request and
                // been lost: every request looks up again under the lock)
                self.relook = true;
            }
            let mut kicked = false;
            if cpu.pending_byte(0) == crate::state::PENDING_KICK
                && cpu.take_pending(crate::state::PENDING_KICK)
            {
                kicked = true;
                // another thread dropped translations ([`CpuState::kick`]): look up again,
                // the take before the lookup's loads (fault::kick_all_running's first fence:
                // a kick that found this request still pending wrote nothing)
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }
            // a request taken below (a kick that found it pending wrote nothing): fenced before
            // the foreign-write check, as the kick take above
            let mut took = false;
            if cpu.pending_byte(0) == crate::state::PENDING_CROSS
                && cpu.take_pending(crate::state::PENDING_CROSS)
            {
                took = true;
                // suspended outside generated code: the host may want to drain its
                // cross-process work first (nonzero: return to it here)
                let f = CROSS_POINT.load(std::sync::atomic::Ordering::Relaxed);
                if f != 0 {
                    self.clean_if_dead(cpu);
                    // SAFETY: registered by the host with this signature.
                    let f: extern "C" fn(*mut CpuState) -> u64 = unsafe { std::mem::transmute(f) };
                    let cp: *mut CpuState = cpu;
                    if idle_while(self.quiet.as_deref(), self.epoch, cp, || f(cpu)) != 0 {
                        // (the taken request may hold a stopper's kick: parked before the run
                        // is left, as below, so an outer run sharing this state, an inline
                        // native call's, does not return from it inside the stop)
                        if parks {
                            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                            crate::mem::park();
                        }
                        return Exit::Boundary(cpu.rip);
                    }
                }
            }
            if cpu.pending_byte(0) == 1 {
                took = true;
                // a suspend request: the guest state is consistent at cpu.rip
                let f = SAFE_POINT.load(std::sync::atomic::Ordering::Relaxed);
                if f != 0 {
                    self.clean_if_dead(cpu);
                    // SAFETY: registered by the host (xtajit) with this signature.
                    let f: extern "C" fn(*mut CpuState) -> u64 = unsafe { std::mem::transmute(f) };
                    // clears the request itself (one arriving meanwhile stays set); nonzero:
                    // the host wants control back here (an exit at the current instruction,
                    // which the host tells from a native boundary itself). Under
                    // split_lock_exact a thread held suspended here counts as parked.
                    let cp: *mut CpuState = cpu;
                    let back = idle_while(self.quiet.as_deref(), self.epoch, cp, || {
                        if parks {
                            crate::mem::parked_while(|| f(cpu))
                        } else {
                            f(cpu)
                        }
                    });
                    if back != 0 {
                        return Exit::Boundary(cpu.rip);
                    }
                } else {
                    cpu.set_pending_byte(0, 0);
                }
            }
            if took {
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }
            if parks && (requested || kicked || took) {
                // Any request taken above may hold a stopper's kick: one that found a request
                // still pending wrote nothing and merged into it, one that landed after this
                // loop's park and after the read of `requested` (taken by the KICK take:
                // `kicked`), or one that merged into a cross mark or met a suspend request (the
                // CROSS and suspend takes: `took`). Taken with no park after it, the thread ran
                // on unkicked; once in native code (its byte 0) the stopper went ahead, and the
                // return from there found no kick and ran guest code inside the stop (e.g.
                // aligned increments lost beside held split operations). The take, a fence,
                // then the stop flag's load in park(): the stopper raised the flag before its
                // kick, so a taken kick's flag is seen here and the thread parks.
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                crate::mem::park();
            }
            if smc::foreign_pending() {
                // a thread that is not ours wrote to translated code (smc.rs on_foreign_fault):
                // that code goes before this thread looks any up; it kicked us here
                smc::drain_foreign();
                if self.foreign.0 == cpu.rip {
                    self.foreign.1 += 1;
                } else {
                    self.foreign = (cpu.rip, 1);
                }
                if self.foreign.1 >= STALE_STEP {
                    // (the interpreter reads the bytes as they are and needs no write
                    // protection, so no new fault kicks it)
                    self.foreign = (0, 0);
                    foreign_step = true;
                    self.burst = (cpu.rip & !(smc::page_size() - 1), FOREIGN_BURST);
                }
            }
            if self.t2f_susp.is_some() {
                // (a call-out's callee returned here through a native boundary or a ring miss:
                // the suspended profile goes on when this is its return)
                // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                if let Some(e) = unsafe { self.t2f_arrived(cpu, false) } {
                    return e;
                }
            }
            if cpu.rip == self.last_exit.0
                && self.shared.epoch.load(std::sync::atomic::Ordering::Acquire) == self.last_exit.1
            {
                return Exit::Boundary(cpu.rip);
            }
            // registered exits (system calls, native-call boundaries) without the lock: the
            // single `last_exit` misses when a thread alternates between two of them (H4)
            if self.shared.exit_set.contains(cpu.rip) {
                self.last_exit = (
                    cpu.rip,
                    self.shared.epoch.load(std::sync::atomic::Ordering::Acquire),
                );
                return Exit::Boundary(cpu.rip);
            }
            if let Some(s) = self.scan_slot {
                stalescan::dispatched(s, cpu.rip);
            }
            if cpu.pending_byte(crate::state::PENDING_FP_THROTTLE) != 0 {
                // FTZ-alone traps throttled after a storm: armed again once the time is up
                fault::fp_throttle_check(cpu);
            }
            let tf = cpu.flags.rflags & crate::state::fl::TF != 0;
            let daz_alone = mxcsr_daz_alone(cpu.mxcsr) && !self.afp;
            let foreign_once = std::mem::take(&mut foreign_step) || self.in_burst(cpu.rip);
            if interp_once
                || daz_alone
                || foreign_once
                || (cpu.fpx != 0 && crate::fpx::interp_now_on(cpu, hw_enables()))
            {
                // an instruction whose generated code trapped on a denormal input under FTZ
                // alone, or every instruction while MXCSR has DAZ without FTZ, which FPCR
                // cannot express (fpcr_stub): the interpreter, exact under any MXCSR. And
                // every instruction while an exception is unmasked in MXCSR or pending in the
                // x87 status word (Config::fp_exceptions): only the interpreter raises them
                let rip = cpu.rip;
                if !interp_once {
                    // (as the single steps below: DEP, exits and native code first)
                    if !exec::verified(rip) {
                        if let Some(e) = verify_page(cpu, rip, cpu.bits32 == 1) {
                            return e;
                        }
                        // (a foreign step stays due: the drain before it forgot the page's
                        // verification, so it always comes here first under Wine)
                        foreign_step = foreign_once;
                        continue;
                    }
                    let _s = lockprof::Site::new(lockprof::STEP);
                    if native::is_step_exit(rip) || self.shared.lock().is_exit(rip) {
                        return Exit::Boundary(rip);
                    }
                    drop(_s);
                    if foreign_once {
                        smc::FOREIGN_STEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else if DAZ_STEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                        // the process's first: a silent 10-50x cliff otherwise
                        eprintln!(
                            "vmmate-x86: warning: FP code runs in the interpreter ({}): MXCSR {:#x} x87 CW {:#x} at {:#x}; VMMATE_X86_STATS counts the steps",
                            if daz_alone {
                                "DAZ without FTZ"
                            } else {
                                "an unmasked FP exception"
                            },
                            cpu.mxcsr,
                            cpu.x87_cw_sw & 0xffff,
                            rip
                        );
                    }
                }
                interp_once = false;
                // debug registers (set at a safe point since a block's FP_STEP exit, or
                // while DAZ is alone): checked around the instruction as on the single-step
                // path (whose own FP_STEP re-runs the instruction itself, below)
                let dbg_on = self.dbg.active();
                if dbg_on && interp::dbg_exec_fault(&self.dbg, cpu) {
                    return Exit::Fault(Fault::SingleStep);
                }
                // SAFETY: guest code at rip is mapped (this fn's contract)
                let acc = dbg_on.then(|| unsafe { interp::dbg_accesses(cpu) });
                // (the interpreter takes new FPSR flags for MXCSR's: FPSR = MXCSR's flags)
                interp::sync_fpsr(cpu);
                // SAFETY: guest code at rip is mapped (this fn's contract); the instruction
                // is a translated one's ([`FP_STEP`]) or checked above
                if let Err(f) = unsafe { interp::step(cpu) } {
                    return Exit::Fault(f);
                }
                // (a CLFLUSH of a given-up page's line it ran)
                self.flush_line();
                cpu.flags.rflags &= !crate::state::RF;
                if let Some(e) = self.dbg_after(cpu, acc, tf) {
                    return e;
                }
                continue;
            }
            // a WoW64 thread in 64-bit code (a far transfer to CS 0x33, "Heaven's gate"): this
            // Jit's translations are 32-bit, so each instruction as a one-instruction block
            // decoded as 64-bit code, the way single steps run (rare; correctness only)
            let code64 = cpu.bits32 == crate::state::WOW_CODE64;
            if code64 && cpu.rip >> 32 != 0 {
                // 64-bit code above 4 GB in a WoW64 process is native (ARM64) code: never run
                // as x86-64 (an execute fault, as for any non-x86 code)
                cpu.fault_addr = cpu.rip;
                cpu.fault_info = crate::state::fault::EXEC;
                return Exit::Fault(Fault::PageFault);
            }
            // debug registers enabled (hardware breakpoints): every instruction on the
            // single-step path, checked before (execute) and after (data) it runs
            let dbg_on = self.dbg.active();
            if tf || code64 || step_once || dbg_on {
                // the trap flag (a debugger single-stepping, or code testing for one): the
                // instruction alone, as a one-instruction block of generated code (guest
                // faults in it are the guest's, as in any block), then the trap
                let rip = cpu.rip;
                // DEP first (outside the lock, as the dispatcher does)
                if !exec::verified(rip) {
                    if let Some(e) = verify_page(cpu, rip, cpu.bits32 == 1) {
                        return e;
                    }
                    continue;
                }
                // an execute breakpoint: a #DB fault before the instruction
                if dbg_on && interp::dbg_exec_fault(&self.dbg, cpu) {
                    return Exit::Fault(Fault::SingleStep);
                }
                // an export served natively whatever the trap flag says (its x86 code cannot
                // stand in): the run loop serves it, then raises the trap after its return
                if !code64 && native::is_step_exit(rip) {
                    return Exit::Boundary(rip);
                }
                // what a data breakpoint may see (decoded before the registers change)
                let acc = if dbg_on {
                    // SAFETY: guest code at rip is mapped (this fn's contract)
                    Some(unsafe { interp::dbg_accesses(cpu) })
                } else {
                    None
                };
                // a REP string instruction traps after each iteration, and a data breakpoint
                // after the iteration that hit it (the interpreter runs one; RIP stays at it
                // while iterations remain)
                if (tf || dbg_on) && !code64 {
                    // SAFETY: guest code at rip is mapped (this fn's contract), DEP checked
                    if let Some(r) = unsafe { interp::step_rep_iteration(cpu) } {
                        if let Err(f) = r {
                            return Exit::Fault(f);
                        }
                        step_once = false;
                        if let Some(e) = self.dbg_after(cpu, acc, tf) {
                            return e;
                        }
                        continue;
                    }
                }
                let (host, enter, data, resume) = {
                    let _s = lockprof::Site::new(lockprof::STEP);
                    let mut j = self.shared.lock();
                    if j.is_exit(rip) {
                        return Exit::Boundary(rip);
                    }
                    if let Some(q) = &self.quiet
                        && j.epoch != self.epoch
                    {
                        // (Config::cache_reclaim: a stepped RET pops the ring, which may predict
                        // into a cache unmapped while this thread was out of generated code; as
                        // the lookup below)
                        // SAFETY: our own ring.
                        unsafe { ring_reset(self.ring, j.stubs.indirect) };
                        self.epoch = j.epoch;
                        q.raise(j.epoch);
                        if !j.retired.is_empty() {
                            j.reclaim_seen = (u64::MAX, 0);
                        }
                        self.entry = None;
                    }
                    match j.compile_single(rip, &mut self.scratch, &mut self.step_hinst, code64) {
                        Ok(h) => (h, j.stubs.enter, j.data, j.stubs.resume),
                        Err(Some(page)) => {
                            drop(j);
                            if let Some(e) = verify_page(cpu, page, cpu.bits32 == 1) {
                                return e;
                            }
                            continue;
                        }
                        Err(None) => {
                            drop(j);
                            // not decodable (or unreadable): raise what the interpreter does
                            if code_avail(rip) == 0 {
                                cpu.fault_addr = rip;
                                cpu.fault_info = crate::state::fault::EXEC;
                                return Exit::Fault(Fault::PageFault);
                            }
                            // (undecodable: the interpreter raises #UD before touching
                            // memory, so no guest fault can happen here)
                            // SAFETY: as below.
                            if let Err(f) = unsafe { interp::step(cpu) } {
                                return Exit::Fault(f);
                            }
                            step_once = false;
                            cpu.flags.rflags &= !crate::state::RF;
                            if let Some(e) = self.dbg_after(cpu, acc, tf) {
                                return e;
                            }
                            continue;
                        }
                    }
                };
                cpu.jit_data = data as u64;
                cpu.resume = resume as u64;
                let hook = STEP_HOOK.load(std::sync::atomic::Ordering::Relaxed);
                if hook != 0 {
                    // SAFETY: set by a test with this signature.
                    let f: extern "C" fn(*mut CpuState) = unsafe { std::mem::transmute(hook) };
                    f(cpu);
                }
                // SAFETY: the enter stub follows the C ABI; the block was just placed.
                let enter: Enter = unsafe { std::mem::transmute::<usize, Enter>(enter) };
                if self.shared.carrier {
                    cpu.flags.to_nzcv();
                }
                // SAFETY: the enter stub's C ABI (cpu, host entry, data, ring); `cpu` is this thread's state and
                // `host` a block of this cache looked up under the lock
                let r = unsafe {
                    enter(
                        cpu,
                        host,
                        data,
                        cpu.jit_ring as usize,
                        self.ic_miss.as_mut_ptr(),
                    )
                };
                step_scratch_done();
                let r = Self::clean_exit_flags(cpu, r);
                bstats_add(vmmate_bstats::col::XT_EXITS, 1);
                match r & 3 {
                    // (its instruction ran in the helper and wrote to translated code)
                    EXIT_FAULT if r >> 2 == SMC_RESUME => cpu.rip = cpu.fault_addr,
                    EXIT_FAULT if r >> 2 == FP_MODE => cpu.rip = cpu.fault_addr,
                    EXIT_FAULT if r >> 2 == SMC_FLUSH => {
                        cpu.rip = cpu.fault_addr;
                        self.flush_line();
                    }
                    // (it trapped on a denormal input: the interpreter runs it here, then the
                    // checks below: its execute breakpoint was checked above, its data
                    // breakpoints and trap come after it)
                    EXIT_FAULT if r >> 2 == FP_STEP => {
                        self.clean_if_dead(cpu);
                        interp::sync_fpsr(cpu);
                        // SAFETY: guest code at rip is mapped (this fn's contract); the
                        // instruction is the one the block just ran up to its trap
                        if let Err(f) = unsafe { interp::step(cpu) } {
                            return Exit::Fault(f);
                        }
                    }
                    // (its RET reached a call-out's resume stub: rip is the return address,
                    // which the run loop's check of a suspended profile sees next)
                    EXIT_FAULT if r >> 2 == T2F_RESUME => {}
                    EXIT_FAULT if (r >> 2) & 0x1fff == IC_DEOPT => self.ic_deopt((r >> 16) as u32),
                    EXIT_FAULT => return Exit::Fault(fault_from(r >> 2)),
                    // left at its entry for a request (suspend, kick): not executed yet
                    EXIT_SAFE => continue,
                    _ => {}
                }
                step_once = false;
                cpu.flags.rflags &= !crate::state::RF;
                if let Some(e) = self.dbg_after(cpu, acc, tf) {
                    return e;
                }
                continue;
            }
            // Re-entry without the lock (taking it costs two signal-mask system calls: SQLite's
            // millions of native-call returns through here spent a third of their time there):
            // no translation was dropped since we last looked, and the block is in the table.
            // An ARM64EC entry (host = ec_call, put there by the indirect stub) is not a block:
            // ec_call exits to the dispatcher for a target with no entry thunk that is not a
            // return (`[RSP-8] != target`), and entering it again from here spun for ever (for
            // example, an ARM64X image's exit thunk continuation). The locked lookup
            // below hands such a target to the host (Exit::Boundary: native code). From a
            // replacement on, the indirect stub enters the new cache's ec_call (the data
            // area's), which is not ours until we take the lock (the published epoch is still
            // ours until the unlock): neither is a block (FLK2).
            if let Some((e, host)) = self.lock_free_hit(cpu.rip) {
                let data = e.data.as_ptr();
                cpu.jit_data = data as u64;
                cpu.resume = e.resume as u64;
                let epoch = self.epoch;
                let via_table =
                    self.scan_slot.is_some() && stalescan::entered(&self.shared, cpu.rip, host);
                // SAFETY: as below.
                let enter: Enter = unsafe { std::mem::transmute::<usize, Enter>(e.enter) };
                if self.shared.carrier {
                    cpu.flags.to_nzcv();
                }
                // SAFETY: as above: `host` came from this cache's table and the epoch is unchanged
                let r = unsafe {
                    enter(
                        cpu,
                        host,
                        data,
                        cpu.jit_ring as usize,
                        self.ic_miss.as_mut_ptr(),
                    )
                };
                let r = Self::clean_exit_flags(cpu, r);
                if self.scan_slot.is_some() {
                    stalescan::exited(&self.shared, host, via_table, r, cpu.rip);
                }
                bstats_add(vmmate_bstats::col::XT_EXITS, 1);
                match r & 3 {
                    EXIT_DISPATCH => self.exits += 1,
                    // (an exit address is never linked: no lock for it)
                    EXIT_LINK if cpu.rip == self.last_exit.0 => {}
                    EXIT_LINK => {
                        // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                        if let Some(e) = unsafe { self.link_exit(cpu, (r & !3) as usize, epoch) } {
                            return e;
                        }
                    }
                    _ if r >> 2 == SMC_STEP => {
                        self.clean_if_dead(cpu);
                        step_once = true;
                    }
                    _ if r >> 2 == SMC_RESUME => cpu.rip = cpu.fault_addr,
                    _ if r >> 2 == FP_MODE => cpu.rip = cpu.fault_addr,
                    _ if r >> 2 == SMC_FLUSH => {
                        cpu.rip = cpu.fault_addr;
                        self.flush_line();
                    }
                    _ if r >> 2 == FP_STEP => {
                        self.clean_if_dead(cpu);
                        interp_once = true;
                    }
                    _ if r >> 2 == SMC_STALE => {
                        self.clean_if_dead(cpu);
                        step_once = self.stale_block(cpu.rip);
                    }
                    _ if r >> 2 == T2F_ASK => {
                        // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                        if let Some(e) = unsafe { self.t2f_ask(cpu, epoch) } {
                            return e;
                        }
                    }
                    _ if r >> 2 == T2F_RESUME => {
                        // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                        if let Some(e) = unsafe { self.t2f_arrived(cpu, true) } {
                            return e;
                        }
                    }
                    EXIT_FAULT if (r >> 2) & 0x1fff == IC_DEOPT => self.ic_deopt((r >> 16) as u32),
                    _ => return Exit::Fault(fault_from(r >> 2)),
                }
                continue;
            }
            let (host, enter, data, epoch) = {
                let _s = lockprof::Site::new(lockprof::LOOKUP);
                let (mut j, busy) = if self.stage_view.is_some() {
                    self.shared.lock_busy()
                } else {
                    (self.shared.lock(), false)
                };
                self.relook = false;
                replay_links(&mut j, &self.deferred[..self.ndefer]);
                self.ndefer = 0;
                replay_put_backs(&mut j, &self.putback[..self.nputback]);
                self.nputback = 0;
                if lockprof::on() {
                    lockprof::lf_flush(&mut self.lf);
                }
                j.stats.exit_dispatch += std::mem::take(&mut self.exits);
                if j.epoch != self.epoch {
                    // translations were dropped: forget predicted returns into them
                    // SAFETY: our own ring.
                    unsafe { ring_reset(self.ring, j.stubs.indirect) };
                    self.epoch = j.epoch;
                    if let Some(q) = &self.quiet {
                        q.raise(j.epoch);
                        // (a retired cache may have waited for this thread only)
                        if !j.retired.is_empty() {
                            j.reclaim_seen = (u64::MAX, 0);
                        }
                    }
                    // (no lock-free re-entry until this epoch's entry is taken below: a lookup
                    // that ends in Step::Again or Load leaves with the lock dropped)
                    self.entry = None;
                }
                self.stage_view = j.stage_view();
                j.stage_now = self.stage_view.is_some_and(|v| busy || v.always);
                let (skip, ticket) = match self.staged.take() {
                    Some((r, t)) => (r, t.map(|t| (r, t))),
                    None => (0, None),
                };
                j.stage_skip = skip;
                j.stage_ticket = ticket;
                // SAFETY: this fn's contract (guest code at `cpu.rip` is mapped) is `lookup`'s
                let step = unsafe { j.lookup_prelock(cpu, &mut self.tc_pre, &mut self.prelock) };
                j.stage_now = false;
                j.stage_skip = 0;
                let left = j.stage_ticket.take();
                if matches!(step, Step::Load(_) | Step::Verify(_) | Step::Again) {
                    // (looked up again: the staged miss stays this thread's)
                    if skip != 0 {
                        self.staged = Some((skip, left.map(|(_, t)| t)));
                    }
                } else if left.is_some() {
                    stage::add(stage::WASTED, 1);
                }
                let host = match step {
                    Step::Run(h) => h,
                    Step::Again => continue,
                    Step::Exit(Exit::Boundary(a)) => {
                        self.last_exit = (a, j.epoch);
                        return Exit::Boundary(a);
                    }
                    Step::Exit(e) => return e,
                    Step::Load(a) => {
                        // the checks that read guest memory, without the lock (file reads too);
                        // signals deferred as under the lock: the cache's own lock and the
                        // allocator are held meanwhile
                        drop(j);
                        let _d = DeferSignals::new();
                        let t = tc::precheck(a);
                        if t.is_none() {
                            ahead::note_miss(&self.shared, a);
                        }
                        self.tc_pre = Some((a, t));
                        continue;
                    }
                    Step::Stage(a) => {
                        // a staging translator mirrored under this hold, then the translation
                        // without the lock, signals deferred as under it
                        let view = self.stage_view;
                        let st = view.and_then(|v| stage::take(&self.shared, &v, a, Some(&*j)));
                        drop(j);
                        let _d = DeferSignals::new();
                        let t = st
                            .zip(view)
                            .and_then(|(st, v)| stage::run(&self.shared, st, &v, a));
                        self.staged = Some((a, t));
                        continue;
                    }
                    Step::Verify(a) => {
                        // Wine's virtual-memory lock is taken by threads that wait for ours
                        let bits32 = j.cfg.bits32;
                        drop(j);
                        if let Some(e) = verify_page(cpu, a, bits32) {
                            self.prelock.clear();
                            return e;
                        }
                        continue;
                    }
                };
                cpu.jit_data = j.data as u64;
                cpu.resume = j.stubs.resume as u64;
                self.hits = j.hits_for_threads();
                self.entry = std::ptr::NonNull::new(j.data).map(|data| Entry {
                    enter: j.stubs.enter,
                    data,
                    resume: j.stubs.resume,
                    ec_call: j.stubs.ec_call,
                    code: j.code_ranges(),
                });
                (host, j.stubs.enter, j.data, j.epoch)
            };
            // SAFETY: the enter stub follows the C ABI.
            let enter: Enter = unsafe { std::mem::transmute::<usize, Enter>(enter) };
            if self.shared.carrier {
                cpu.flags.to_nzcv();
            }
            // SAFETY: as in Jit::run; the cache's code stays mapped even if replaced.
            let r = unsafe {
                enter(
                    cpu,
                    host,
                    data,
                    cpu.jit_ring as usize,
                    self.ic_miss.as_mut_ptr(),
                )
            };
            let r = Self::clean_exit_flags(cpu, r);
            if self.scan_slot.is_some() {
                stalescan::exited(&self.shared, host, false, r, cpu.rip);
            }
            bstats_add(vmmate_bstats::col::XT_EXITS, 1);
            match r & 3 {
                EXIT_DISPATCH => self.exits += 1,
                EXIT_LINK if cpu.rip == self.last_exit.0 => {}
                EXIT_LINK => {
                    // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                    if let Some(e) = unsafe { self.link_exit(cpu, (r & !3) as usize, epoch) } {
                        return e;
                    }
                }
                _ if r >> 2 == SMC_STEP => {
                    self.clean_if_dead(cpu);
                    step_once = true;
                }
                _ if r >> 2 == SMC_RESUME => cpu.rip = cpu.fault_addr,
                _ if r >> 2 == FP_MODE => cpu.rip = cpu.fault_addr,
                _ if r >> 2 == SMC_FLUSH => {
                    cpu.rip = cpu.fault_addr;
                    self.flush_line();
                }
                _ if r >> 2 == FP_STEP => {
                    self.clean_if_dead(cpu);
                    interp_once = true;
                }
                _ if r >> 2 == SMC_STALE => {
                    self.clean_if_dead(cpu);
                    step_once = self.stale_block(cpu.rip);
                }
                _ if r >> 2 == T2F_ASK => {
                    // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                    if let Some(e) = unsafe { self.t2f_ask(cpu, epoch) } {
                        return e;
                    }
                }
                _ if r >> 2 == T2F_RESUME => {
                    // SAFETY: this fn's contract (guest code at cpu.rip is mapped)
                    if let Some(e) = unsafe { self.t2f_arrived(cpu, true) } {
                        return e;
                    }
                }
                EXIT_FAULT if (r >> 2) & 0x1fff == IC_DEOPT => self.ic_deopt((r >> 16) as u32),
                _ => return Exit::Fault(fault_from(r >> 2)),
            }
        }
    }

    /// The block at `rip` found its guest bytes changed at entry ([`SMC_STALE`]): drop it (and
    /// whatever else covers `rip`), so the next lookup translates the bytes there now. Code
    /// rewritten as fast as it is translated would never run: the [`STALE_STEP`]th stale exit
    /// in a row at one address runs its instruction in the interpreter instead (true).
    fn flush_line(&mut self) {
        let line = FLUSH_LINE.replace(0);
        if line != 0 {
            FLUSHED_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _s = lockprof::Site::new(lockprof::FLUSH);
            self.shared.lock().invalidate(line, 64);
        }
    }

    /// Does the instruction at `rip` run in the interpreter as part of a foreign step's burst
    /// ([`FOREIGN_BURST`]: the same host page, instructions left)? Ends the burst otherwise.
    fn in_burst(&mut self, rip: u64) -> bool {
        let (page, left) = self.burst;
        if left == 0 || rip & !(smc::page_size() - 1) != page {
            self.burst = (0, 0);
            return false;
        }
        self.burst.1 = left - 1;
        true
    }

    fn stale_block(&mut self, rip: u64) -> bool {
        let n = GIVEN_UP_STALE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < STALE_LOG && self.shared.lock().cfg.check_every_block {
            // (no further than the page's end: the block's own bytes were just read there)
            let len = 8.min(smc::page_size() - (rip & (smc::page_size() - 1)));
            let b: Vec<u8> = (0..len)
                // SAFETY: the entry check has just read the block's bytes at `rip`.
                .map(|i| unsafe { std::ptr::read_volatile((rip + i) as *const u8) })
                .collect();
            eprintln!(
                "vmmate-x86: stale block {n}: rip {rip:#x} bytes {b:02x?} {}",
                smc::audit(rip)
            );
        }
        if self.stale.0 == rip {
            self.stale.1 += 1;
        } else {
            self.stale = (rip, 1);
        }
        if self.stale.1 >= STALE_STEP {
            self.stale = (0, 0);
            return true;
        }
        let _s = lockprof::Site::new(lockprof::STALE);
        self.shared.lock().invalidate_written(rip, 1);
        false
    }
}

/// Publish the indirect-table entry `(guest, host)` at `p` with one 16-byte store, after
/// everything stored before it (the block's code and records).
///
/// Generated code reads entries lock-free with one LDP, and the indirect stub writes ARM64EC
/// entries `(target, ec_call)` lock-free with one STP (both single-copy atomic for 16-byte
/// aligned pairs, FEAT_LSE2). This store used to be three (key 0, host, key) under the lock: an
/// STP of the stub landing in between, in the same slot, left the dispatcher's key with the
/// stub's host, `(x64 return address, ec_call)`. The next return there went to ec_call, found no
/// entry thunk and `[RSP-8] == target` (the address the RET had just popped), took it for a
/// return into ARM64EC code and branched to the x64 bytes as ARM64: an execute fault at the
/// guest return address after an indirect Vulkan call (`call [vkCmdBindDescriptorSets]`), once
/// in hours of play (emu-9). The reverse interleaving paired an ARM64EC key with a block's
/// host code.
///
/// # Safety
/// `p` is a 16-byte aligned table entry.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn table_store(p: *mut u64, guest: u64, host: u64) {
    // SAFETY: caller's contract; DMB orders the earlier stores before the pair.
    unsafe {
        std::arch::asm!(
            "dmb ish",
            "stp {g}, {h}, [{p}]",
            g = in(reg) guest,
            h = in(reg) host,
            p = in(reg) p,
            options(nostack, preserves_flags)
        );
    }
}

/// The key of empty slot `slot` of the indirect table: 0, except in slot 0, guest 0's own,
/// where it is 1 (a key that hashes elsewhere, so no lookup ever matches it). Generated code
/// compares the slot's key with the target and branches to the slot's host code: a key 0 left
/// in slot 0 sent a guest null call or jump (x16 = 0) to whatever host address the slot held,
/// a dropped block's code or address 0, instead of the dispatcher and a guest access violation.
pub(crate) const fn table_empty_key(slot: usize) -> u64 {
    (slot == 0) as u64
}

/// The table slot of guest address `guest`.
pub(crate) const fn table_hash(guest: u64) -> usize {
    ((guest ^ (guest >> 12)) & ((1 << data::TABLE_BITS) - 1)) as usize
}

/// Empty the indirect table at `t`, entry by entry with 16-byte stores: the indirect stub may
/// store an entry meanwhile, and a byte-wise clear could leave half of it (a key with host 0).
///
/// # Safety
/// `t` is the 16-byte aligned table of `1 << TABLE_BITS` entries.
#[cfg(target_arch = "aarch64")]
unsafe fn table_clear(t: *mut u64) {
    // SAFETY: entry 0 of the table (caller's contract).
    unsafe { table_vacate(t, 0) };
    for k in 1..1usize << data::TABLE_BITS {
        // SAFETY: entry k of the table (caller's contract).
        unsafe {
            std::arch::asm!(
                "stp xzr, xzr, [{p}]",
                p = in(reg) t.add(2 * k),
                options(nostack, preserves_flags)
            );
        }
    }
}

/// Empty entry `slot` at `p` with one 16-byte store (a key-only clear left `(0, old host)`:
/// a null target ran a dropped block, see [`table_empty_key`]).
///
/// # Safety
/// `p` is the 16-byte aligned entry `slot` of a table.
#[cfg(target_arch = "aarch64")]
unsafe fn table_vacate(p: *mut u64, slot: usize) {
    // SAFETY: caller's contract.
    unsafe {
        std::arch::asm!(
            "stp {k}, xzr, [{p}]",
            k = in(reg) table_empty_key(slot),
            p = in(reg) p,
            options(nostack, preserves_flags)
        );
    }
}

/// Read the entry at `p` as generated code does: one 16-byte LDP (single-copy atomic for an
/// aligned pair with FEAT_LSE2, [`check_lse2`]), then a load barrier (acquire: the block's
/// code and records were stored before [`table_store`]'s DMB).
///
/// # Safety
/// `p` is a 16-byte aligned table entry.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn table_read(p: *const u64) -> (u64, u64) {
    let (k, h): (u64, u64);
    // SAFETY: caller's contract.
    unsafe {
        std::arch::asm!(
            "ldp {k}, {h}, [{p}]",
            "dmb ishld",
            k = out(reg) k,
            h = out(reg) h,
            p = in(reg) p,
            options(nostack, preserves_flags)
        );
    }
    (k, h)
}

/// The translated block for `guest` in the indirect table of the data area at `data`, read
/// lock-free with one 16-byte load as generated code does. (Two 8-byte loads of key, host,
/// key tore: a slot going `(G, H1)` → `(E, ec_call)` → `(G, H2)` between them read
/// `(G, ec_call)`, the pair behind an execute fault in a game; emu-9b.)
fn table_lookup(data: *mut u8, guest: u64) -> Option<usize> {
    if guest == 0 {
        return None;
    }
    // SAFETY: the index is masked to the table, which lives as long as the Jit (and its
    // retired data are never unmapped while threads run); entries are 16-byte aligned.
    let (k, host) = unsafe {
        table_read(data.add(data::TABLE as usize + table_hash(guest) * 16) as *const u64)
    };
    (k == guest && host != 0).then_some(host as usize)
}

/// The CPU features the JIT's code needs, all present from the M1 on (vmmate-hostcaps
/// `M1_BASELINE`; chip matrix in docs/designs/sota-apple-silicon.md): FEAT_LSE (CASAL, CASPAL,
/// SWPAL, LDADDAL...), FEAT_LRCPC2 (LDAPUR / STLUR, a64.rs), FEAT_CRC32 (CRC32C for the SSE4.2
/// CRC32, a64.rs), FEAT_FlagM (CFINV in tier 2, tier2/lower.rs) and FEAT_LSE2: 16-byte LDP/STP
/// of an aligned pair are single-copy atomic only with it, and the indirect table's lock-free
/// readers and writers rely on that. Checked once per process; without any of them the JIT refuses to
/// start (a torn entry runs x64 bytes as ARM64, a missing instruction is SIGILL in guest code).
/// The name stays from when LSE2 was the only check.
pub fn check_lse2() {
    static MISSING: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    let missing = MISSING.get_or_init(missing_jit_features);
    // (cached before any signal handler reads the counter: fault.rs's FP throttle)
    has_ecv();
    assert!(
        missing.is_empty(),
        "vmmate-x86: this CPU lacks {missing:?}, which the JIT's generated code requires \
         (every Apple M-series chip has them; a VM or emulator may hide them)"
    );
}

/// FEAT_FlagM (CFINV, RMIF, SETF8/16): every Apple core from M1 on has it; [`Config::carrier_on`]
/// needs it. Checked once per process.
pub fn has_flagm() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(detect_flagm)
}

#[cfg(target_os = "macos")]
fn detect_flagm() -> bool {
    vmmate_hostcaps::feature("FEAT_FlagM")
}

#[cfg(target_os = "linux")]
fn detect_flagm() -> bool {
    // HWCAP_FLAGM (1 << 27)
    // SAFETY: getauxval has no preconditions.
    unsafe { libc::getauxval(libc::AT_HWCAP) & (1 << 27) != 0 }
}

/// FEAT_PMULL (PMULL/PMULL2 .1Q, the 64x64 carry-less product): every Apple M-series chip has
/// it (Crypto extension), but it is optional in Armv8, so the translator asks before it lowers
/// PCLMULQDQ to it; without it PCLMULQDQ takes the interpreter helper. Checked once per process.
pub fn has_pmull() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(detect_pmull)
}

#[cfg(target_os = "macos")]
fn detect_pmull() -> bool {
    vmmate_hostcaps::feature("FEAT_PMULL")
}

#[cfg(target_os = "linux")]
fn detect_pmull() -> bool {
    // HWCAP_PMULL (4)
    // SAFETY: getauxval has no preconditions.
    unsafe { libc::getauxval(libc::AT_HWCAP) & (1 << 4) != 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_pmull() -> bool {
    false
}

/// `VMMATE_X86_MASKMOV` as the engine reads it (`Config::maskmov_inline`, x86-emulator.md 10.54,
/// on by default since 10.55): on unless the variable is exactly `0`.
pub fn maskmov_switch() -> bool {
    maskmov_from(std::env::var("VMMATE_X86_MASKMOV").ok().as_deref())
}

/// [`maskmov_switch`]'s rule over a value: `0` turns it off; unset or `1` leave it on, and any
/// other value (`off`, `""`, `" 0"`) also leaves it on and says so once on stderr.
pub fn maskmov_from(v: Option<&str>) -> bool {
    static NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    match v {
        Some("0") => false,
        None | Some("1") => true,
        Some(other) => {
            if !NOTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "vmmate-x86: VMMATE_X86_MASKMOV={other:?} not recognised: on (only 0 turns it off)"
                );
            }
            true
        }
    }
}

/// FEAT_AES (AESE/AESD/AESMC/AESIMC): every Apple M-series chip has it (Crypto extension), but
/// it is optional in Armv8, so the translator asks before it lowers AES-NI to it (without it the
/// interpreter helper runs them) and CPUID reports the crypto group only with it (`VMMATE_X86_CRYPTO`, cpuid.rs).
/// Checked once per process.
pub fn has_aes() -> bool {
    *HAS_AES.get_or_init(detect_aes)
}

static HAS_AES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Tests: run as if this CPU lacked FEAT_AES (the translator then sends AES-NI and VAES to the
/// interpreter helper). Takes effect only before the first [`has_aes`]; returns [`has_aes`]'s
/// answer from then on, so a test asserts it is false.
#[doc(hidden)]
pub fn without_feat_aes() -> bool {
    let _ = HAS_AES.set(false);
    has_aes()
}

#[cfg(target_os = "macos")]
fn detect_aes() -> bool {
    vmmate_hostcaps::feature("FEAT_AES")
}

#[cfg(target_os = "linux")]
fn detect_aes() -> bool {
    // HWCAP_AES (3)
    // SAFETY: getauxval has no preconditions.
    unsafe { libc::getauxval(libc::AT_HWCAP) & (1 << 3) != 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_aes() -> bool {
    false
}

/// Does this CPU have FEAT_ECV (CNTVCTSS_EL0, the self-synchronised counter view: Apple M2 and
/// later; M1 has none)? Checked once at run time (`vmmate_hostcaps` on macOS, HWCAP2_ECV on
/// Linux); `VMMATE_X86_ECV=0` forces the M1 path (ISB + CNTVCT_EL0).
pub fn has_ecv() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static ECV: AtomicU8 = AtomicU8::new(0);
    match ECV.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let off = std::env::var("VMMATE_X86_ECV").as_deref() == Ok("0");
            let v = !off && host_ecv();
            ECV.store(1 + v as u8, Ordering::Relaxed);
            v
        }
    }
}

#[cfg(target_os = "macos")]
fn host_ecv() -> bool {
    vmmate_hostcaps::feature("FEAT_ECV")
}

#[cfg(target_os = "linux")]
fn host_ecv() -> bool {
    // HWCAP2_ECV (bit 19)
    // SAFETY: getauxval has no preconditions.
    unsafe { libc::getauxval(libc::AT_HWCAP2) & (1 << 19) != 0 }
}

/// The host CPU features that change the code the translator emits, as this process sees them
/// (the run-time probes with their switches applied): a translation made under one set is not
/// valid under another (CNTVCTSS_EL0 is undefined on an M1; AESE and PMULL without the Crypto
/// extension), so the persistent cache's codegen key covers them (tc.rs, audit B4). Every
/// feature test in an emitter belongs here. The features the JIT requires
/// ([`check_lse2`]) are not listed: without them it does not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostFeatures {
    /// [`has_ecv`]: LFENCE; RDTSC reads CNTVCTSS_EL0 (M2 and later), else ISB + CNTVCT_EL0.
    pub ecv: bool,
    /// [`has_aes`]: AES-NI and VAES lower to AESE/AESD/AESMC/AESIMC, else the helper.
    pub aes: bool,
    /// [`has_pmull`]: PCLMULQDQ lowers to PMULL, else the helper.
    pub pmull: bool,
    /// [`has_frintts`]: Config::simd_lower's conversions to integers use FRINT32*/FRINT64*.
    pub frintts: bool,
    /// [`has_afp`]: FEAT_AFP (Config::afp takes effect only with it).
    pub afp: bool,
}

pub(crate) fn host_features() -> HostFeatures {
    HostFeatures {
        ecv: has_ecv(),
        aes: has_aes(),
        pmull: has_pmull(),
        frintts: has_frintts(),
        afp: has_afp(),
    }
}

/// Does this CPU have FEAT_AFP (FPCR.AH, FIZ, NEP: M4 and later, absent on M1-M3)? Checked
/// once per process (vmmate-hostcaps).
pub fn has_afp() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| vmmate_hostcaps::host().features.afp)
}

/// Does this CPU have FEAT_FRINTTS (FRINT32Z/X, FRINT64Z/X: Apple M1 and later)? Checked once per
/// process; without it Config::simd_lower keeps today's conversions to integers.
pub fn has_frintts() -> bool {
    *HAS_FRINTTS.get_or_init(detect_frintts)
}

static HAS_FRINTTS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Tests: run as if this CPU lacked FEAT_FRINTTS ([`without_feat_aes`]'s rules).
#[doc(hidden)]
pub fn without_feat_frintts() -> bool {
    let _ = HAS_FRINTTS.set(false);
    has_frintts()
}

#[cfg(target_os = "macos")]
fn detect_frintts() -> bool {
    vmmate_hostcaps::feature("FEAT_FRINTTS")
}

#[cfg(target_os = "linux")]
fn detect_frintts() -> bool {
    // HWCAP2_FRINT (8)
    // SAFETY: getauxval has no preconditions.
    unsafe { libc::getauxval(libc::AT_HWCAP2) & (1 << 8) != 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_frintts() -> bool {
    false
}

/// JIT-required feature names this CPU lacks.
#[cfg(target_os = "macos")]
fn missing_jit_features() -> Vec<&'static str> {
    [
        "FEAT_LSE",
        "FEAT_LSE2",
        "FEAT_LRCPC",
        "FEAT_LRCPC2",
        "FEAT_CRC32",
        "FEAT_FlagM",
    ]
    .into_iter()
    .filter(|f| !vmmate_hostcaps::feature(f))
    .collect()
}

#[cfg(target_os = "linux")]
fn missing_jit_features() -> Vec<&'static str> {
    // HWCAP_ATOMICS (8): FEAT_LSE; HWCAP_LRCPC (15); HWCAP_ILRCPC (26): FEAT_LRCPC2;
    // HWCAP_USCAT (25): unaligned single-copy atomicity, which Linux reports for FEAT_LSE2;
    // HWCAP_CRC32 (7); HWCAP_FLAGM (27)
    // SAFETY: getauxval has no preconditions.
    let hw = unsafe { libc::getauxval(libc::AT_HWCAP) };
    [
        ("FEAT_LSE", 8),
        ("FEAT_LSE2", 25),
        ("FEAT_LRCPC", 15),
        ("FEAT_LRCPC2", 26),
        ("FEAT_CRC32", 7),
        ("FEAT_FlagM", 27),
    ]
    .into_iter()
    .filter(|&(_, bit)| hw & (1 << bit) == 0)
    .map(|(f, _)| f)
    .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn missing_jit_features() -> Vec<&'static str> {
    vec!["FEAT_LSE2 (no detection on this OS)"]
}

/// `Config::native_fpcr` runs generated code under FPCR.FZ16 for MXCSR.DAZ and compares FPCR's
/// bit 19 with the word it kept: without FEAT_FP16 that bit is RES0 and reads 0, so a guest
/// with DAZ would take the fold at every inline native return and lose DAZ. Every Apple
/// M-series chip has it (vmmate-hostcaps `M1_BASELINE`). Checked once per process, and only
/// by a [`Jit`] with the switch on.
fn check_fp16() {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    assert!(
        *HAS.get_or_init(host_fp16),
        "vmmate-x86: this CPU lacks FEAT_FP16, which VMMATE_X86_NATIVE_FPCR=1 requires \
         (every Apple M-series chip has it; a VM or emulator may hide it)"
    );
}

#[cfg(target_os = "macos")]
fn host_fp16() -> bool {
    vmmate_hostcaps::feature("FEAT_FP16")
}

#[cfg(target_os = "linux")]
fn host_fp16() -> bool {
    // SAFETY: getauxval has no preconditions.
    hwcap_fp16(unsafe { libc::getauxval(libc::AT_HWCAP) })
}

/// HWCAP_FPHP (9) and HWCAP_ASIMDHP (10): half-precision scalar and vector arithmetic.
#[cfg(target_os = "linux")]
fn hwcap_fp16(hw: u64) -> bool {
    hw & (1 << 9 | 1 << 10) == 1 << 9 | 1 << 10
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn host_fp16() -> bool {
    false
}

/// Empty every entry of the return ring at `ring` (`data::RING_SIZE` bytes): key 0, host the
/// indirect stub at `indirect`. A guest return to address 0 matches an empty key; with a host of
/// 0 it branched to host address 0 (a host fault, not the guest's access violation). The indirect
/// stub looks 0 up like any target (slot 0 never matches) and the dispatcher raises the fault.
///
/// No generated code reads the ring meanwhile (the contract below), so the entries are plain
/// stores (no per-entry barrier as in [`table_store`]: 4096 DMBs per call, under the Jit lock on
/// every epoch change) and one DMB ISH at the end orders them before the thread's next entry.
///
/// # Safety
/// `ring` is a return ring of this process (`data::RING_SIZE` bytes, 16-byte aligned) that no
/// generated code is using meanwhile.
pub(crate) unsafe fn ring_empty(ring: usize, indirect: usize) {
    let p = ring as *mut u64;
    for k in 0..data::RING_SIZE / 16 {
        // SAFETY: entry k of the caller's ring, which nothing reads meanwhile.
        unsafe {
            p.add(2 * k).write(0);
            p.add(2 * k + 1).write(indirect as u64);
        }
    }
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// Bytes mapped for a thread's return ring: four ring sizes, room for [`ring_layout`].
const RING_MAP: usize = 4 * data::RING_SIZE;

/// Where a thread's ring starts in its mapping at `m` (page aligned, [`RING_MAP`] bytes): at
/// an odd multiple of `RING_SIZE` (`R = B + RING_SIZE`, `B` aligned to twice the size), with
/// 16 bytes below and above it mapped. Generated code without `Config::dispatch2` keeps its
/// cursor in `[R, R + RING_SIZE)` with a 16-bit BFI. With it (XPERF-DISPATCH,
/// docs/designs/x86-dispatch2.md) the cursor lives in `[R, R + RING_SIZE]` and starts at
/// `R + RING_SIZE` (empty: `JitThread::run`):
/// - a push (`stp [RING, #-16]!; orr RING, RING, #RING_SIZE`) from `R` writes the spare slot
///   at `B + RING_SIZE - 16` and the ORR takes the cursor to the top entry (`R + RING_SIZE -
///   16`, whose bit RING_SIZE is set like every cursor's but the top's): that push's entry
///   is lost, as the oldest is when the ring is full; from anywhere else the bit is already
///   set;
/// - a pop (`ldp [RING], #16`) from `R + RING_SIZE` reads the sentinel [`ring_reset`] writes
///   there (key 0, host the indirect stub), leaving the cursor at `R + RING_SIZE + 16`, the one
///   value outside, which the indirect stub, where every pop that reads the sentinel goes,
///   clamps back (`build_stubs`).
fn ring_layout(m: usize) -> usize {
    let b = (m + 2 * data::RING_SIZE - 1) & !(2 * data::RING_SIZE - 1);
    b + data::RING_SIZE
}

/// The ring push's word (`stp x9, x10, [x24, #-16]!`, Tr::ring_push_body under dispatch2).
const RING_PUSH_WORD: u32 = 0xa9bf_2b09;

/// The host page size ring mappings were made with (0: none yet), for [`ring_wrap_fault`].
static RING_PAGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `Config::ring_fault` needs a guard below the mapped page under the ring, inside the ring's
/// own mapping: a host page smaller than the ring (4 or 16 KB, not 64 KB).
pub(crate) fn ring_fault_fits() -> bool {
    static FITS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // SAFETY: sysconf has no preconditions.
    *FITS.get_or_init(|| (unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize) < data::RING_SIZE)
}

/// Ring pushes [`ring_wrap_fault`] sent back to the top (statistics, tests).
pub static RING_WRAPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Runs that started on the ring the last run left ([`Config::ring_keep`]; statistics, tests).
pub static RING_KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `Config::ring_fault`: the fault at `addr` is a ring push (its word at the PC) whose
/// cursor x24 ran off the ring's bottom through the page below it into the guard below that
/// (the ring R is an odd multiple of RING_SIZE, `ring_layout`; the push writes x24 - 16, in
/// [R - RING_SIZE, R - page)): x24 = R + RING_SIZE, the empty top, and the push runs again.
///
/// # Safety
/// A signal handler's machine context of the faulting thread, `addr` its fault address.
pub(crate) unsafe fn ring_wrap_fault(mc: host::Mc, addr: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let page = RING_PAGE.load(Relaxed);
    if page == 0 {
        return false;
    }
    // SAFETY: the caller's context.
    let ss = unsafe { host::ss(mc) };
    // SAFETY: as above.
    let cur = unsafe { (*ss).__x[24] } as usize;
    let rs = data::RING_SIZE;
    if cur.wrapping_sub(16) != addr || addr > usize::MAX - rs {
        return false;
    }
    let r = (addr + rs - 1) & !(rs - 1);
    if (r / rs) & 1 == 0 || addr < r - rs || addr >= r - page {
        return false;
    }
    // SAFETY: as above.
    let pc = unsafe { (*ss).__pc } as usize;
    if pc & 3 != 0
        || !cache::contains(pc as u64)
        // SAFETY: the instruction that made this data access (the address matched its base
        // register), mapped and readable as all generated code is.
        || unsafe { *(pc as *const u32) } != RING_PUSH_WORD
    {
        return false;
    }
    // SAFETY: as above.
    unsafe { (*ss).__x[24] = (r + rs) as u64 };
    RING_WRAPS.fetch_add(1, Relaxed);
    true
}

/// A new ring mapping (`RING_MAP` bytes at `m`) and its ring (`ring_layout`): only the host
/// pages that hold the spare slot, the ring and the sentinel are accessible, every other page
/// of the mapping is a guard (PROT_NONE), so a cursor that left its domain faults instead of
/// writing past the ring.
fn ring_map() -> (usize, usize) {
    // SAFETY: fresh anonymous mapping, no access until the mprotect below.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            RING_MAP,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(m != libc::MAP_FAILED);
    let ring = ring_layout(m as usize);
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // (ring is a multiple of RING_SIZE, so of any host page size up to it; ring_layout leaves
    // at least RING_SIZE below it and above its sentinel inside the mapping)
    assert!(page.is_power_of_two() && page <= data::RING_SIZE);
    // SAFETY: [ring - page, ring + RING_SIZE + page) lies inside the mapping just made.
    let r = unsafe {
        libc::mprotect(
            (ring - page) as *mut libc::c_void,
            data::RING_SIZE + 2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    assert_eq!(r, 0, "ring mprotect");
    RING_PAGE.store(page, std::sync::atomic::Ordering::Relaxed);
    (m as usize, ring)
}

/// [`ring_empty`], the entries of the page below the ring ([`ring_below`]) and the sentinel
/// entry above the ring's top (key 0, host `indirect`): the entry a pop past the top reads
/// under `Config::dispatch2` ([`ring_layout`]).
///
/// # Safety
/// As [`ring_empty`], for a ring [`ring_map`] made.
pub(crate) unsafe fn ring_reset(ring: usize, indirect: usize) {
    let s = (ring + data::RING_SIZE) as *mut u64;
    // SAFETY: the 16 bytes above the caller's ring, inside its mapping (ring_layout).
    unsafe {
        s.write(0);
        s.add(1).write(indirect as u64);
    }
    for p in (ring - ring_below()..ring).step_by(16) {
        // SAFETY: an entry of the page below the ring, mapped with it (ring_map).
        unsafe {
            (p as *mut u64).write(0);
            (p as *mut u64).add(1).write(indirect as u64);
        }
    }
    // SAFETY: the caller's.
    unsafe { ring_empty(ring, indirect) };
}

/// The bytes below a ring that hold entries: under `Config::ring_fault` pushes go on past the
/// ring's bottom through the page below it ([`ring_map`] maps it with the ring) until the
/// guard under that page sends the cursor back to the top ([`ring_wrap_fault`]).
fn ring_below() -> usize {
    RING_PAGE.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`Config::cache_reclaim`]: empty the return ring of a thread out of generated code from
/// another thread ([`Jit::reclaim`]), the page below it ([`ring_below`]) and the sentinel
/// included: every entry (key 0, the current
/// cache's indirect stub), each one 16-byte store (single-copy atomic, FEAT_LSE2), as the
/// ring's own pushes and pops access entries, so a thread that came back meanwhile reads
/// either its own entry or an empty one, never half of each.
///
/// # Safety
/// `ring` is a live thread's ring ([`ring_layout`]), mapped for the call.
unsafe fn ring_scrub(ring: usize, indirect: usize) {
    for p in (ring - ring_below()..=ring + data::RING_SIZE).step_by(16) {
        // SAFETY: an entry of the ring, of the page below it ([`ring_below`]) or the sentinel
        // above its top, 16-byte aligned.
        unsafe {
            std::arch::asm!(
                "stp xzr, {h}, [{p}]",
                h = in(reg) indirect as u64,
                p = in(reg) p,
                options(nostack, preserves_flags)
            );
        }
    }
}

impl Drop for JitThread {
    fn drop(&mut self) {
        // (an invocation still suspended: its head's profile back for other threads)
        self.t2f_abandon();
        if let Some(q) = &self.quiet {
            // (no reclaimer reads the ring or a state through it once this returns; a run left
            // for good may still show its state)
            q.ring.store(0, std::sync::atomic::Ordering::SeqCst);
            q.cpu
                .store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
            q.epoch
                .store(QUIET_OUT, std::sync::atomic::Ordering::SeqCst);
            wait_quiet_readers();
        }
        if lockprof::on() {
            lockprof::lf_flush(&mut self.lf);
        }
        // SAFETY: our own ring mapping.
        unsafe { libc::munmap(self.ring_map as *mut libc::c_void, RING_MAP) };
    }
}

/// `Config::cache_reclaim`, in ec_call before the in-emulator byte is cleared (the thread is
/// out of generated code from then on): count the call in `ec_parks`, and make `resume` this
/// cache's resume stub (an ADR patched once it is placed: returns its position and register),
/// the stub the callee comes back through and the cache whose code runs until the thread has
/// left it, which `Jit::reclaim` then keeps. Both stores before the byte's (DMB ISHST), which
/// the reclaimer reads first. Clobbers `r`.
fn park_mark(a: &mut Asm, r: R) -> (usize, R) {
    a.ldr_uoff(4, r, ST, off::EC_PARKS);
    a.add_imm(false, r, r, 1);
    a.str_uoff(4, r, ST, off::EC_PARKS);
    let at = a.pos();
    a.adr(r, 0);
    a.str_uoff(8, r, ST, off::RESUME);
    a.dmb_ishst();
    (at, r)
}

/// `Config::dispatch2` (`ring_layout`): the cursor a pop of the sentinel leaves 16 bytes above
/// the ring's top, the one cursor whose 16 bytes lower is a multiple of twice the ring size,
/// back to the top; any other cursor stays (x17 and NZCV clobbered).
fn ring2_clamp(a: &mut Asm, carrier: bool) {
    a.sub_imm(true, 17, RING, 16);
    if carrier {
        // (NZCV-CARRIER: transfer code leaves NZCV alone; T0 is free wherever this runs)
        let ok = a.and_imm(true, T0, 17, 2 * data::RING_SIZE as u64 - 1);
        debug_assert!(ok);
        let keep = a.cbz_fwd(true, true, T0);
        a.mov(true, RING, 17);
        let here = a.pos();
        a.fix_bcond(keep, here);
        return;
    }
    let ok = a.tst_imm(true, 17, 2 * data::RING_SIZE as u64 - 1);
    debug_assert!(ok);
    a.csel(true, RING, 17, RING, Cond::Eq);
}

/// Called by the run loop at a safe point when `CpuState::pending` requests a suspension
/// (the host delivers the suspend with the guest state as the thread's context); a nonzero
/// result makes the run return `Exit::Boundary(rip)` at that point.
pub static SAFE_POINT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Called by the run loop when `CpuState::pending` is [`crate::state::PENDING_CROSS`] (the
/// thread was suspended outside generated code); a nonzero result makes the run return
/// `Exit::Boundary(rip)` there, as [`SAFE_POINT`]'s does.
pub static CROSS_POINT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Predicate: is this address native (non-x86) code?
pub type NativeCheck = std::sync::Arc<dyn Fn(u64) -> bool + Send + Sync>;

const CACHE_SIZE: usize = 64 << 20;

/// [`Config::fallsb_churn`]: translations at an entry a write dropped that came back from other
/// bytes, in one host page, that make it churny (HotSpot's inline-cache and entry-barrier
/// patches, a freed nmethod's space reused); one is a JIT's first patch after it wrote the code.
pub const FALLSB_REWRITES: u32 = 2;
/// ... the translations made since a page's last such one ([`coverage::TRANSLATED_BLOCKS`])
/// after which it is quiet again (no clock: a run's shapes do not depend on its timing).
pub const FALLSB_QUIET: u64 = 1 << 14;
/// ... the least host bytes made again after writes that make a cache churning.
pub const FALLSB_FILL_MIN: u64 = 4 << 20;
/// ... the pages kept before those quiet again are forgotten (all of them when none is).
const FALLSB_PAGES_MAX: usize = 4096;

/// [`Jit::churn`]'s causes.
pub const CHURN_FLUSH: usize = 0;
pub const CHURN_SMC: usize = 1;
pub const CHURN_OTHER: usize = 2;
/// The oldest unit's blocks, evicted ([`Config::cache_units`]).
pub const CHURN_EVICT: usize = 3;
/// [`Config::cc128`]'s code cache: the whole ±128 MiB reach of a B/BL, so a block at the start
/// still reaches the last word of the patch arena at the end (and back).
const CACHE_SIZE_CC128: usize = 128 << 20;
/// [`Config::cache_units`]'s most live caches (each thread's lock-free entry holds their
/// ranges in its one cache line).
pub const MAX_UNITS: usize = 6;
/// Veneers made ([`Jit::veneer`]).
pub static VENEERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Units evicted ([`Config::cache_units`]).
pub static UNITS_EVICTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Retired caches unmapped ([`Config::cache_reclaim`]).
pub static RECLAIMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Reclaim looks that freed nothing while a retired cache waited (a thread still in it, or
/// in a native call made from generated code; [`Config::cache_reclaim`]).
pub static RECLAIM_HELD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Retired caches whose unmapping waited for a further epoch: a late ARM64EC entry into them
/// was found after their first scan, which should never happen ([`Config::cache_reclaim`]).
pub static RECLAIM_LATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Blocks whose guest span covers more pages than this are not indexed by page (Jit::wide).
pub(crate) const WIDE_PAGES: u64 = 64;

impl Jit {
    pub fn new(cfg: Config) -> Self {
        Self::with_cache(cfg, cfg.cache_size())
    }

    /// [`Jit::new`] with a code cache of `size` bytes (a staging translator of [`ahead`]
    /// holds only its stubs there).
    pub(crate) fn with_cache(cfg: Config, size: usize) -> Self {
        let cfg = levers_forced(cfg);
        // `VMMATE_X86_TIER2_FORCE=<iterations>` (tests: the gate's tier-2 pass, design 10.1):
        // tier 2 on in every Jit with that many profiled iterations (1..=4096); test-hooks only.
        #[cfg(feature = "test-hooks")]
        let cfg = match std::env::var("VMMATE_X86_TIER2_FORCE")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
        {
            Some(n) if (1..=4096).contains(&n) => Config { tier2: n, ..cfg },
            _ => cfg,
        };
        // ... and `VMMATE_X86_TIER2_I386_FORCE=1`: 32-bit translators too (the i386 suite's
        // tier-2 pass); test-hooks only
        #[cfg(feature = "test-hooks")]
        let cfg = match std::env::var("VMMATE_X86_TIER2_I386_FORCE").as_deref() {
            Ok("1") => Config {
                tier2_i386: true,
                ..cfg
            },
            _ => cfg,
        };
        // VMMATE_X86_PROBE: every probed instruction starts its own translation
        let cfg = probe::config(cfg);
        let cfg = fault_flags_refusals(cfg);
        let cfg = Config {
            addr32_fold: cfg.addr32_fold && cfg.bits32 && addr32_guard(),
            addr32_carry: cfg.addr32_carry && cfg.addr32_fold && cfg.bits32 && addr32_guard(),
            lock_faultsplit: cfg.lock_faultsplit && cfg.lock_inline,
            // (Config::ring_keep: the cursor a run keeps is the one its last exit stored)
            ring_keep: cfg.ring_keep && cfg.call_cont,
            ..cfg
        };
        check_lse2();
        if cfg.native_fpcr {
            check_fp16();
        }
        // (Config::lock_faultsplit: a split locked operand's alignment fault is ours)
        if !matches!(cfg.tso, Tso::None | Tso::Hardware) || cfg.lock_faultsplit {
            fault::install();
        }
        // the FPCR.IDE traps of MXCSR.FTZ alone (fpcr_stub)
        fault::install_fp();
        let mut cache = CodeCache::new(size);
        // SAFETY: fresh anonymous read/write mapping for the constants and the table.
        let data = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                data::SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert!(data != libc::MAP_FAILED);
        let data = data as *mut u8;
        // SAFETY: the table of the fresh mapping (zero: every slot but 0 is already empty).
        unsafe { table_vacate(data.add(data::TABLE as usize) as *mut u64, 0) };
        // SAFETY: the constants live in the first 64 bytes of our mapping.
        unsafe {
            let w32 = data as *mut u32;
            for k in 0..4 {
                *w32.add(k) = 0xffc0_0000;
                *w32.add(4 + k) = 0x0040_0000;
            }
            let w64 = data as *mut u64;
            for k in 0..2 {
                *w64.add(4 + k) = 0xfff8_0000_0000_0000;
                *w64.add(6 + k) = 0x0008_0000_0000_0000;
                *w64.add(8 + k) = 0x8040_2010_0804_0201;
            }
        }
        crate::mem::set_split_asym(cfg.split_asym);
        let stubs = build_stubs(
            &mut cache,
            cfg.inline_ec,
            cfg.ec_count_off,
            cfg.call_cont,
            cfg.count_ind,
            cfg.ec_ret_slot,
            cfg.native_fpcr && cfg.inline_ec && !cfg.bits32,
            (cfg.native_fpcr || cfg.fp_exceptions != crate::fpx::Switch::Off || cfg.afp)
                && cfg.inline_ec
                && !cfg.bits32,
            cfg.fp_exceptions != crate::fpx::Switch::Off,
            if cfg.fp_exceptions == crate::fpx::Switch::On {
                hw_enables()
            } else {
                0
            },
            cfg.split_lock_exact,
            cfg.split_dmb(),
            cfg.dispatch2,
            cfg.afp,
            cfg.carrier_on(),
            FpMode::of(&cfg),
            cfg.ind_probe_on(),
            cfg.cache_reclaim,
            cfg.stub_mat,
            cfg.bits32 && cfg.ic_miss_trim,
        );
        let stub_bytes = cache.used;
        if cfg.jitapp {
            JITAPP_ON.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let mut j = Jit {
            cfg,
            cache,
            stubs,
            stub_bytes,
            data,
            blocks: AddrMap::default(),
            by_page: AddrMap::default(),
            code_pages: std::collections::BTreeSet::new(),
            wide: AddrSet::default(),
            loop_targets: AddrSet::default(),
            align_pending: (0, 0),
            by_host: std::collections::BTreeMap::new(),
            dead: Dead::new(),
            exits: AddrSet::default(),
            spin_heads: Default::default(),
            spin_no: HashMap::new(),
            spin_no_len: 0,
            stage_t2: false,
            stage_mode: stage::OFF,
            stage_always: false,
            stage_now: false,
            stage_skip: 0,
            stage_ticket: None,
            stage_live_publish: false,
            stage_publishing: false,
            prelock_slots: HashMap::new(),
            prelock_slots_epoch: 0,
            prelock_none: prelock::Memo::new(),
            prelock_record: false,
            spin_span: (u64::MAX, 0),
            exit_set: std::sync::Arc::new(native::ExitSet::new()),
            natives: AddrMap::default(),
            bodies: AddrMap::default(),
            pred_gpr: None,
            pred_gpr64: None,
            native: None,
            resolver: None,
            harena: Vec::new(),
            live_memo: AddrMap::default(),
            ic_tries: AddrMap::default(),
            ic_inl_hint: None,
            ic_inl_used: false,
            ic_inl_tried: HashSet::default(),
            ic_inl_refused: HashSet::default(),
            ic_deopt_meta: Vec::new(),
            ic_deopt_slots_accounted: 0,
            inl_copies: AddrMap::default(),
            reloc_buf: Vec::with_capacity(64),
            code_buf: Vec::new(),
            xscr: translate::Scratch::default(),
            hits: cfg
                .lockfree_hits
                .then(|| Box::new(hitindex::HitIndex::new())),
            pub_runs: Vec::new(),
            pub_ends: Vec::new(),
            pub_pages: Vec::new(),
            pages_buf: Vec::new(),
            merge_buf: Vec::new(),
            heap_slots_set: false,
            x64_heap_set: false,
            step_hinst: std::ptr::null_mut(),
            perturb_salt: 0,
            dry_reads: Vec::new(),
            dry_pred: false,
            dry_limited: false,
            dry_bytes: Vec::new(),
            dry_ec: Vec::new(),
            dry_bad: false,
            memo_lo: u64::MAX,
            memo_hi: 0,
            ahead: Vec::new(),
            ahead_memo: AddrMap::default(),
            #[cfg(test)]
            live_in_calls: 0,
            #[cfg(test)]
            live_in_misses: 0,
            track_reads: false,
            tc_on: false,
            images: tc::Images::default(),
            tc_load: false,
            tc_verify: None,
            dry_memo: AddrMap::default(),
            code_lo: u64::MAX,
            code_hi: 0,
            stats: Stats::default(),
            retired: Vec::new(),
            quiet: Vec::new(),
            reclaim_seen: (u64::MAX, 0),
            pending_drop: Vec::new(),
            units: Vec::new(),
            veneers: Default::default(),
            force_veneers: false,
            churn: [(0, 0); 4],
            drop_cause: CHURN_OTHER,
            prev_rips: Default::default(),
            again: (0, 0),
            owner: std::ptr::null(),
            smc_id: None,
            smc_quiet: 0,
            smc_drain: false,
            alias: smc::AliasIndex::default(),
            smc_dropped: AddrMap::default(),
            fallsb_pages: AddrMap::default(),
            fallsb_again: (0, 0, false),
            fallsb_prev_live: 0,
            fallsb_fill_min: FALLSB_FILL_MIN,
            fallsb_fill: false,
            fallsb_ver: 0,
            stale_book: Default::default(),
            need_verify: None,
            smc_retries: 0,
            publish_unchecked: false,
            check_all: false,
            check_untracked: false,
            unit_veto: None,
            tierup_failed: std::collections::BTreeSet::new(),
            unit_heat_map: std::collections::BTreeMap::new(),
            // A non-zero unit_heat implies hot-entry units only when units are enabled (`unit_cap > 0`),
            // matching `set_unit_hot` (so `VMMATE_X86_UNIT=0` does not stall back edges).
            unit_hot: cfg.unit_heat > 0 && cfg.unit_cap > 0,
            tc_tierup: true,
            unit_t2_stop: false,
            unit_now: false,
            t2f_call: false,
            block_short: false,
            block_reach: 0,
            untracked_retry: false,
            ec_pending: Vec::new(),
            epoch: 0,
            wall_tags: AddrMap::default(),
            ahead_exec: false,
            ahead_pred: false,
            ahead_stop: false,
            publish_untabled: false,
            t2: tier2::T2::default(),
            dormant: AddrMap::default(),
            keeps: AddrMap::default(),
            dormant_lo: u64::MAX,
            dormant_hi: 0,
            dormant_new: Vec::new(),
            dormant_unindexed: false,
            dormant_pages: std::collections::BTreeSet::new(),
            parking: false,
            unindex_rips: Vec::with_capacity(if cfg.jitapp { UNINDEX_RIPS } else { 0 }),
            unindex_pages: Vec::with_capacity(if cfg.jitapp { UNINDEX_PAGES } else { 0 }),
        };
        j.fill_host_slots();
        // (a second Jit of the process with another configuration: no cache)
        j.tc_on = tc::enabled_for(&cfg) && tc::init(&cfg);
        j.tc_load = j.tc_on && tc::loads_on();
        j.track_reads = j.tc_on || tcdry::on();
        j
    }

    pub fn config(&self) -> Config {
        self.cfg
    }

    /// `Config::region_max`: is `a` inside a mapped PE image (any base)? Code a JIT writes into
    /// anonymous memory (V8, .NET) is mostly translated once per entry, where a region's tail
    /// duplication multiplies the translation work (Octane: 12x the guest instructions, 5x the
    /// compile time). A header scan at 64 KiB granules, at most 256 MiB below `a`, memoized
    /// per granule.
    pub(crate) fn in_image(&mut self, a: u64) -> bool {
        #[cfg(feature = "test-hooks")]
        if TEST_IMAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| r.contains(&a))
        {
            return true;
        }
        self.images.of_within(a, 4096).is_some()
    }

    /// `Config::call_inline_big`: count a block's big leaf copies in (`up`) or out
    /// ([`Self::inl_copies`]). No allocation when counting out (a write fault's drop).
    fn inl_count(&mut self, leaves: &[u64], up: bool) {
        for &a in leaves {
            if up {
                let n = self.inl_copies.entry(a).or_default();
                *n = n.saturating_add(1);
            } else if let Some(n) = self.inl_copies.get_mut(&a) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.inl_copies.remove(&a);
                }
            }
        }
    }

    pub fn add_exit(&mut self, a: u64) {
        if self.exits.insert(a) {
            self.dormant_clear();
            tcdry::DIGEST_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.exit_set.insert(a);
            // Blocks translated before this exit was known may run through it: only those
            // covering the address (an image loading late no longer drops every translation,
            // H4; direct branches into such a block are unlinked with it)
            self.invalidate(a, 1);
        }
    }

    /// Bind a native implementation to guest address `a` (H1/H2; i386): its translation calls
    /// it first while the entry window matches. Replaces an earlier binding of `a`.
    pub fn bind_native(&mut self, a: u64, b: native::NativeBind) {
        self.dormant_clear();
        tcdry::DIGEST_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.natives.insert(a, b);
        self.invalidate(a, 1);
    }

    /// Remove `a`'s native binding (its next translation is the x86 code alone).
    pub fn unbind_native(&mut self, a: u64) {
        self.dormant_clear();
        tcdry::DIGEST_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.natives.remove(&a).is_some() {
            self.invalidate(a, 1);
        }
    }

    pub(crate) fn ncall_landing(&self, leaf: bool) -> usize {
        if leaf {
            self.stubs.ncall_leaf_landing
        } else {
            self.stubs.ncall_landing
        }
    }

    /// The address of `a`'s body word (see `bodies`), created on first use.
    pub(crate) fn body_slot(&mut self, a: u64) -> u64 {
        let w = *self
            .bodies
            .entry(a)
            .or_insert_with(|| Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0))));
        w as *const std::sync::atomic::AtomicU64 as u64
    }

    fn clear_bodies(&mut self) {
        for w in self.bodies.values() {
            w.store(0, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn native_at(&self, a: u64) -> Option<native::NativeBind> {
        if self.natives.is_empty() {
            return None;
        }
        self.natives.get(&a).copied()
    }

    /// Install the native-code predicate (drops existing translations).
    pub fn set_native_check(&mut self, f: NativeCheck) {
        self.native = Some(f);
        self.flush();
    }

    /// The process's ARM64EC code bitmap (`PEB->EcCodeBitMap`), read by the indirect-branch
    /// stub to enter native code inline ([`Config::inline_ec`]).
    pub fn set_ec_bitmap(&mut self, map: u64) {
        self.dormant_clear();
        // SAFETY: our data area; the slot is 8-byte aligned.
        unsafe { *(self.data.add(data::EC_MAP as usize) as *mut u64) = map };
    }

    /// Where the current cache's blocks can be: past its stubs and before its patch arena
    /// (every block, of either tier and loaded or translated, is pushed there).
    fn code_range(&self) -> (usize, usize) {
        (
            self.cache.base + self.stub_bytes,
            self.cache.base + self.cache.size,
        )
    }

    /// [`Self::code_range`] of the current cache, then of each older unit
    /// ([`Config::cache_units`], newest first); empty ranges after them.
    fn code_ranges(&self) -> [(usize, usize); MAX_UNITS] {
        let mut r = [(0, 0); MAX_UNITS];
        r[0] = self.code_range();
        for (k, u) in self.units.iter().rev().take(MAX_UNITS - 1).enumerate() {
            r[k + 1] = (u.cache.base + u.stub_bytes, u.cache.base + u.cache.size);
        }
        r
    }

    /// The base of the live cache holding `at` (the current one, or an older unit).
    fn cache_base(&self, at: usize) -> Option<usize> {
        std::iter::once(&self.cache)
            .chain(self.units.iter().map(|u| &u.cache))
            .find(|c| c.holds(at))
            .map(|c| c.base)
    }

    /// The live cache holding `at` (the current one, or an older unit).
    fn cache_at(&mut self, at: usize) -> Option<&mut CodeCache> {
        std::iter::once(&mut self.cache)
            .chain(self.units.iter_mut().map(|u| &mut u.cache))
            .find(|c| c.holds(at))
    }

    /// Where a branch at `from` enters `th`: `th` itself within B/BL reach, else a veneer in
    /// `from`'s cache ([`Config::cache_units`]); None when no veneer fits there.
    fn link_to(&mut self, from: usize, th: usize) -> Option<usize> {
        let crosses = self.force_veneers && self.cache_base(from) != self.cache_base(th);
        if a64::b_reaches(from, th) && !crosses {
            return Some(th);
        }
        self.veneer(from, th)
    }

    /// `LDR X17, #8; BR X17; .quad th` in the cache holding `from` (past its cursor, as a
    /// block: an older unit keeps the room its replacement left), one per target there. X17 is
    /// scratch at every block entry (a block entered from the dispatcher assumes nothing in it).
    /// A link through it is undone at its slot (`incoming`), so a veneer left behind is never
    /// entered again.
    fn veneer(&mut self, from: usize, th: usize) -> Option<usize> {
        let base = self.cache_base(from)?;
        if let Some(&v) = self.veneers.get(&(base, th)) {
            return Some(v);
        }
        let c = self.cache_at(from)?;
        if c.remaining() < 16 {
            return None;
        }
        let v = c.push(&[a64::LDR_X17_LIT8, a64::BR_X17, th as u32, (th >> 32) as u32]);
        self.veneers.insert((base, th), v);
        VENEERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(v)
    }

    /// Write host slot `s` (process-wide address loaded by generated code).
    pub(crate) fn set_host_slot(&mut self, s: HostSlot, v: u64) {
        // SAFETY: our data area; the slot is 8-byte aligned and below TABLE.
        unsafe { *(self.data.add(s.off() as usize) as *mut u64) = v };
    }

    /// HeapT0's slots, filled once (when the Jit is made if the host registered HeapT0 by
    /// then, else when a block first uses it).
    pub(crate) fn heap_slots(&mut self) {
        if self.heap_slots_set || self.x64_heap_set {
            return;
        }
        if let Some(h) = native::HEAP_T0.get().copied() {
            self.set_host_slot(HostSlot::HeapClasses, h.classes);
            self.set_host_slot(HostSlot::HeapSpanmap, h.spanmap);
            self.set_host_slot(HostSlot::HeapGens, h.gens);
            self.heap_slots_set = true;
        }
    }

    /// Protect `addr`'s `[-8, +16)` x64-heap entry window under this Jit's SMC owner, returning
    /// the owner only if SMC is enabled and actively watching every page of the window.
    fn x64_heap_protect_window(&mut self, addr: u64) -> Option<smc::Owner> {
        let me = self.smc_id?;
        if !smc::enabled() || addr < native::X64_HEAP_PRE {
            return None;
        }
        let lo = addr - native::X64_HEAP_PRE;
        let hi = addr.saturating_add(native::X64_HEAP_POST);
        smc::protect(me, &mut self.alias, lo, lo + 1);
        smc::protect(me, &mut self.alias, hi - 1, hi);
        (smc::watching(me, lo) && smc::watching(me, hi - 1)).then_some(me)
    }

    fn x64_heap_window_watching(me: smc::Owner, addr: u64) -> bool {
        addr >= native::X64_HEAP_PRE
            && smc::watching(me, addr - native::X64_HEAP_PRE)
            && smc::watching(me, addr.saturating_add(native::X64_HEAP_POST) - 1)
    }

    /// Arm the live guard slot for `alloc_ec` (`alloc = true`) or `free_ec` (`false`) only after
    /// verifying its pre-bind bytes, SMC-protecting its entry and `.hexpthk` fast-forward target
    /// pages, re-verifying bytes after protection, and completing the SeqCst handshake with
    /// `smc::release_written`. Disarms the slot (and its thunk) on any mismatch or untracked page.
    pub(crate) fn x64_heap_arm_export(&mut self, alloc: bool) -> bool {
        use std::sync::atomic::Ordering;
        let Some(h) = native::X64_HEAP.get().copied() else {
            return false;
        };
        let (ec_slot, thunk_slot, watch_ec, watch_ffwd) = if alloc {
            (
                native::X64_HEAP_ALLOC_EC,
                native::X64_HEAP_ALLOC_THUNK,
                native::WATCH_ALLOC_EC,
                native::WATCH_ALLOC_FFWD,
            )
        } else {
            (
                native::X64_HEAP_FREE_EC,
                native::X64_HEAP_FREE_THUNK,
                native::WATCH_FREE_EC,
                native::WATCH_FREE_FFWD,
            )
        };
        let w = h.watch(alloc);
        let t = &native::X64_HEAP_TABLE;
        let disarm_both = || {
            t[ec_slot as usize / 8].store(native::x64_heap_next_poison(), Ordering::Release);
            t[thunk_slot as usize / 8].store(native::x64_heap_next_poison(), Ordering::Release);
        };
        if !w.matches() {
            disarm_both();
            return false;
        }
        native::x64_heap_note_watch(watch_ec, w.addr);
        if w.ffwd_addr != 0 {
            native::x64_heap_note_watch(watch_ffwd, w.ffwd_addr);
        }
        let v0 = t[ec_slot as usize / 8].load(Ordering::SeqCst);
        let Some(me) = self.x64_heap_protect_window(w.addr) else {
            disarm_both();
            return false;
        };
        if w.ffwd_addr != 0 && self.x64_heap_protect_window(w.ffwd_addr).is_none() {
            disarm_both();
            return false;
        }
        // Pre-publish check: never publish the live guard if a write already cleared tracking or
        // modified the entry window before we arm.
        let ready = Self::x64_heap_window_watching(me, w.addr)
            && (w.ffwd_addr == 0 || Self::x64_heap_window_watching(me, w.ffwd_addr))
            && w.matches();
        if !ready {
            disarm_both();
            return false;
        }
        #[cfg(feature = "test-hooks")]
        native::run_x64_heap_pre_publish_hook(w.addr);
        // Generation-tagged poison + CAS publish, closing the arm/disarm race completely:
        //   - Every disarm swaps in a fresh, distinct poison word (`X64_HEAP_POISON_BASE - gen`,
        //     even when the slot is already poisoned), eliminating ABA.
        //   - `v0` is loaded after `x64_heap_note_watch` and BEFORE `x64_heap_protect_window` /
        //     the pre-check.
        //   - Disarm between `v0` load and CAS: the slot now holds a fresh poison != `v0`, so the
        //     CAS fails and the guard is never published after a write.
        //   - Disarm after CAS: `smc::release_written`'s `x64_heap_disarm_range` swaps the guard
        //     to a fresh poison BEFORE `mprotect` grants write access, so no hook byte is ever
        //     written while the guard is live.
        //   - Write before `v0` load: caught by `x64_heap_protect_window` + the pre-check
        //     (`watching` is false or `w.matches()` fails); if a faulting writer had not yet
        //     retried its store, re-protecting forces another fault + disarm before the store.
        //   - `fence(SeqCst)` + post-check remain as a second line of defence.
        if t[ec_slot as usize / 8]
            .compare_exchange(v0, w.addr, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            #[cfg(feature = "test-hooks")]
            native::X64_HEAP_CAS_FAILS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        let still = Self::x64_heap_window_watching(me, w.addr)
            && (w.ffwd_addr == 0 || Self::x64_heap_window_watching(me, w.ffwd_addr))
            && w.matches();
        if !still {
            disarm_both();
            return false;
        }
        true
    }

    /// Learn (once per kind) and arm an import thunk (`ff 25 <disp32>`, e.g. kernel32!HeapFree)
    /// after SMC-protecting its `[-8, +16)` window and verifying its bytes and IAT slot.
    pub(crate) fn x64_heap_arm_thunk(
        &mut self,
        alloc: bool,
        thunk: u64,
        slot: u64,
        win: [u8; native::X64_HEAP_WIN],
    ) -> bool {
        use std::sync::atomic::Ordering;
        let Some(h) = native::X64_HEAP.get().copied() else {
            return false;
        };
        let (ec, tw_slot, sw_slot, orig_slot, watch_idx, watch_cell) = if alloc {
            (
                h.alloc_ec,
                native::X64_HEAP_ALLOC_THUNK,
                native::X64_HEAP_ALLOC_THUNK_SLOT,
                native::X64_HEAP_ALLOC_THUNK_ORIG,
                native::WATCH_ALLOC_THUNK,
                &native::X64_HEAP_ALLOC_THUNK_WATCH,
            )
        } else {
            (
                h.free_ec,
                native::X64_HEAP_FREE_THUNK,
                native::X64_HEAP_FREE_THUNK_SLOT,
                native::X64_HEAP_FREE_THUNK_ORIG,
                native::WATCH_FREE_THUNK,
                &native::X64_HEAP_FREE_THUNK_WATCH,
            )
        };
        let t = &native::X64_HEAP_TABLE;
        let tw = watch_cell.get_or_init(|| {
            t[sw_slot as usize / 8].store(slot, Ordering::Release);
            t[orig_slot as usize / 8].store(thunk, Ordering::Release);
            native::ThunkWatch {
                addr: thunk,
                slot,
                bytes: win,
            }
        });
        if tw.addr != thunk || tw.slot != slot {
            return false;
        }
        let disarm = || {
            t[tw_slot as usize / 8].store(native::x64_heap_next_poison(), Ordering::Release);
        };
        if !tw.matches(ec) {
            disarm();
            return false;
        }
        native::x64_heap_note_watch(watch_idx, tw.addr);
        let v0 = t[tw_slot as usize / 8].load(Ordering::SeqCst);
        let Some(me) = self.x64_heap_protect_window(tw.addr) else {
            disarm();
            return false;
        };
        // Pre-publish check + generation-tagged CAS publish (see `x64_heap_arm_export` for the
        // complete ordering proof; `fence(SeqCst)` + post-check remain as a second line of defence).
        if !Self::x64_heap_window_watching(me, tw.addr) || !tw.matches(ec) {
            disarm();
            return false;
        }
        #[cfg(feature = "test-hooks")]
        native::run_x64_heap_pre_publish_hook(tw.addr);
        if t[tw_slot as usize / 8]
            .compare_exchange(v0, tw.addr, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            #[cfg(feature = "test-hooks")]
            native::X64_HEAP_CAS_FAILS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        let still = Self::x64_heap_window_watching(me, tw.addr) && tw.matches(ec);
        if !still {
            disarm();
            return false;
        }
        true
    }

    /// Re-arm any x64-heap guard slots depended on by `deps` (used after `revive` so a block
    /// parked by a same-page unrelated write resumes hitting the leaves if bytes still match).
    fn x64_heap_rearm_deps(&mut self, deps: &[u64]) {
        if !self.x64_heap_set || deps.is_empty() {
            return;
        }
        let Some(h) = native::X64_HEAP.get().copied() else {
            return;
        };
        for &d in deps {
            if d == h.alloc_ec {
                self.x64_heap_arm_export(true);
            } else if d == h.free_ec {
                self.x64_heap_arm_export(false);
            } else if let Some(tw) = native::X64_HEAP_ALLOC_THUNK_WATCH.get()
                && d == tw.addr
                && self.x64_heap_arm_export(true)
            {
                self.x64_heap_arm_thunk(true, tw.addr, tw.slot, tw.bytes);
            } else if let Some(tw) = native::X64_HEAP_FREE_THUNK_WATCH.get()
                && d == tw.addr
                && self.x64_heap_arm_export(false)
            {
                self.x64_heap_arm_thunk(false, tw.addr, tw.slot, tw.bytes);
            }
        }
    }

    /// The x64 heap binding's slots: true once filled (when a site is first translated or a
    /// cached block is loaded after the host registered [`native::X64Heap`] and vmmate-heap
    /// enabled its descriptor). Live guard slots are armed only for exports/thunks whose bytes
    /// still match and whose pages SMC is watching.
    pub(crate) fn x64_heap_slots(&mut self) -> bool {
        if self.x64_heap_set {
            return true;
        }
        let Some(h) = native::X64_HEAP.get().copied() else {
            return false;
        };
        if native::HEAP_T0.get().is_some() || self.heap_slots_set {
            return false;
        }
        let Some((teb, alloc, free)) = h.leaves() else {
            return false;
        };
        use std::sync::atomic::Ordering::Release;
        native::x64_heap_init_zero_slots();
        let t = &native::X64_HEAP_TABLE;
        t[native::X64_HEAP_ALLOC_LEAF as usize / 8].store(alloc, Release);
        t[native::X64_HEAP_FREE_LEAF as usize / 8].store(free, Release);
        t[native::X64_HEAP_TEB as usize / 8].store(teb, Release);
        t[native::X64_HEAP_ALLOC_EC_ORIG as usize / 8].store(h.alloc_ec, Release);
        t[native::X64_HEAP_FREE_EC_ORIG as usize / 8].store(h.free_ec, Release);
        self.set_host_slot(HostSlot::X64_HEAP, t.as_ptr() as u64);
        self.x64_heap_set = true;
        if self.x64_heap_arm_export(true)
            && let Some(tw) = native::X64_HEAP_ALLOC_THUNK_WATCH.get()
        {
            self.x64_heap_arm_thunk(true, tw.addr, tw.slot, tw.bytes);
        }
        if self.x64_heap_arm_export(false)
            && let Some(tw) = native::X64_HEAP_FREE_THUNK_WATCH.get()
        {
            self.x64_heap_arm_thunk(false, tw.addr, tw.slot, tw.bytes);
        }
        true
    }

    fn fill_host_slots(&mut self) {
        let hits = self.hits.as_ref().map_or(0, |h| h.base() as u64);
        self.set_host_slot(HostSlot::HitIndex, hits);
        self.set_host_slot(HostSlot::EcCall, self.stubs.ec_call as u64);
        self.set_host_slot(HostSlot::Interp, helper_interp as *const () as u64);
        self.set_host_slot(HostSlot::Cond, helper_cond as *const () as u64);
        self.set_host_slot(
            HostSlot::Materialize,
            helper_materialize as *const () as u64,
        );
        self.set_host_slot(HostSlot::SaveCf, helper_save_cf as *const () as u64);
        self.set_host_slot(HostSlot::TraceBlock, helper_trace_block as *const () as u64);
        self.set_host_slot(
            HostSlot::SpinWait,
            spinwait::helper_spinwait as *const () as u64,
        );
        self.set_host_slot(HostSlot::X87Trig, crate::x87::trig::K.as_ptr() as u64);
        self.set_host_slot(
            HostSlot::X87ScreenRollbacks,
            translate::X87_SCREEN_ROLLBACKS.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87ScreenSkips,
            translate::X87_SCREEN_SKIPS.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87F64Rollbacks,
            translate::X87_F64_ROLLBACKS.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87F64Skips,
            translate::X87_F64_SKIPS.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87Pc64Entries,
            translate::X87_PC64_ENTRIES.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87RangeEntries,
            translate::X87_RANGE_ENTRIES.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87NeonSideExits,
            translate::X87_NEON_SIDE_EXITS.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87NeonZoneEntries,
            translate::X87_NEON_ZONE_ENTRIES.as_ptr() as u64,
        );
        self.set_host_slot(
            HostSlot::X87StaticForwardDeopts,
            translate::X87_STATIC_FORWARD_DEOPTS.as_ptr() as u64,
        );
        self.heap_slots();
    }

    /// An x64 `ret` instruction in memory the EC bitmap does not mark ([`data::X64_RET`]).
    /// Units only at hot entries (x86-unit.md §7; the i386 translator, which has no persistent
    /// cache to tier up from): a miss translates a block or region, and a back edge's link tiers
    /// its target up into a unit. Without units (`Config::unit_cap` 0) it stays off.
    /// `VMMATE_X86_TC_TIERUP=0` (xtajit): no tier-up of cache-loaded blocks at back edges
    /// ([`Self::tc_tierup`]), with or without units; under [`Self::unit_hot`] a miss's canonical
    /// block still tiers up, and an untranslated hot entry still forms a unit (880 row 134 T1).
    pub fn set_tc_tierup(&mut self, on: bool) {
        self.tc_tierup = on;
    }

    /// Units stop at heads tier 2 holds ([`Self::unit_t2_stop`]). xtajit: x64 on unless
    /// `VMMATE_X86_UNIT_T2STOP=0`; i386 only with `=1`, until its 7z-q1 screen
    /// (decided 20 Nov).
    pub fn set_unit_t2_stop(&mut self, on: bool) {
        self.unit_t2_stop = on;
    }

    pub fn set_unit_hot(&mut self, on: bool) {
        self.unit_hot = on && self.cfg.unit_cap > 0;
    }

    /// STAGE-MISS's mode ([`stage`]: stage::OFF, CANON or LIVE).
    pub fn set_stage_miss(&mut self, mode: u8) {
        self.stage_mode = mode;
    }

    /// Stage every miss, not only those that find the lock busy (tests).
    pub fn set_stage_always(&mut self, on: bool) {
        self.stage_always = on;
    }

    /// What a thread needs to stage a miss outside the lock; None where misses are not staged
    /// (records off or no cache loads, and STAGE-JIT off or single steps; no write tracking,
    /// i386, the cache's verify mode).
    fn stage_view(&self) -> Option<stage::View> {
        let rec = self.stage_mode != stage::OFF && self.tc_load;
        let jit = self.cfg.stage_jit && !self.cfg.single_step;
        ((rec || jit)
            && self.smc_id.is_some()
            && !self.cfg.bits32
            && tc::mode() != tc::Mode::Verify)
            .then(|| stage::View {
                cfg: if self.stage_mode == stage::LIVE {
                    self.cfg
                } else {
                    unitrt::canonical(self.cfg)
                },
                live: self.cfg,
                rec,
                jit,
                stubs: self.resolver.is_some(),
                always: self.stage_always,
                fallsb_ver: self.fallsb_ver,
            })
    }

    /// Publish the record or translation this thread staged for `rip` (its lookup or link): a
    /// record through the cache's load path, a translation through [`Jit::stage_jit_publish`];
    /// None when it has none for `rip` or it was refused (counted).
    fn stage_take(&mut self, rip: u64) -> Option<usize> {
        let t = match self.stage_ticket.take() {
            Some((r, stage::Staged::Rec(t))) if r == rip => t,
            Some((r, stage::Staged::Jit(s))) if r == rip => return self.stage_jit_publish(rip, s),
            other => {
                self.stage_ticket = other;
                return None;
            }
        };
        let t0 = std::time::Instant::now();
        self.stage_live_publish = self.stage_mode == stage::LIVE;
        self.stage_publishing = true;
        let h = self.tc_try_inner(rip, Some(t), false, &mut Vec::new());
        self.stage_publishing = false;
        self.stage_live_publish = false;
        stage::add(stage::PUBLISH_NS, t0.elapsed().as_nanos() as u64);
        stage::add(
            if h.is_some() {
                stage::PUBLISHED
            } else {
                stage::REFUSED
            },
            1,
        );
        h
    }

    /// STAGE-JIT ([`stage`], docs/designs/x86-stage-jit.md): publish the translation of `rip`
    /// (code outside any image) this thread made outside the lock. Refused (None, counted by
    /// cause, and `rip` compiled as before) when the translations, exits or bindings changed
    /// since it began, a binding or deferred range is pending, or a page it read is no longer
    /// verified x86 code. Else its pages are write-protected first and every byte it read is
    /// compared with memory (revive's order: a write before the protection is seen here, one
    /// after it faults, waits for this lock and drops the block), then it is placed and
    /// published as a fresh translation ([`Jit::publish`], whose checks apply).
    fn stage_jit_publish(&mut self, rip: u64, s: Box<stage::JitOut>) -> Option<usize> {
        let mut s = *s;
        let t0 = std::time::Instant::now();
        let native = |a: u64| self.native.as_ref().is_some_and(|f| f(a));
        let ends = |s: &stage::JitOut| {
            s.out
                .bounds
                .iter()
                .flat_map(|&(_, g)| [g, g + 15])
                .chain(
                    s.reads
                        .iter()
                        .flat_map(|&(a, n)| [a, a + u64::from(n.max(1)) - 1]),
                )
                .collect::<Vec<u64>>()
        };
        let ids: Option<Vec<usize>> = s
            .out
            .relocs
            .iter()
            .map(|r| s.stubs.iter().position(|&x| x == r.2))
            .collect();
        debug_assert_eq!(
            format!("{:?}", s.cfg),
            format!("{:?}", self.cfg),
            "a staged translation's Config is the live one"
        );
        let cause = if s.epoch != self.epoch {
            Some(stage::JR_EPOCH)
        } else if s.ver != tcdry::DIGEST_VERSION.load(std::sync::atomic::Ordering::Relaxed) {
            Some(stage::JR_VERSION)
        } else if deferred::pending() || bind_pending() {
            Some(stage::JR_PENDING)
        } else if self.cfg.jitapp && self.dormant.contains_key(&rip) {
            Some(stage::JR_PARKED)
        } else if !ends(&s).iter().all(|&a| exec::verified(a) && !native(a))
            || !s.ec.iter().all(|&a| native(a))
        {
            Some(stage::JR_PAGES)
        } else if ids.is_none() {
            Some(stage::JR_RELOC)
        } else {
            None
        };
        let refuse = |k| {
            stage::jit_add(k);
            stage::add(stage::PUBLISH_NS, t0.elapsed().as_nanos() as u64);
            None
        };
        if let Some(k) = cause {
            return refuse(k);
        }
        let me = self.smc_id?;
        let mask = !(smc::page_size() - 1);
        let mut last = u64::MAX;
        for a in ends(&s) {
            if a & mask != last {
                last = a & mask;
                smc::protect(me, &mut self.alias, a, a + 1);
            }
        }
        let mut at = 0;
        let mut buf = [0u8; 64];
        for &(a, n) in &s.reads {
            // (the pages protected above are those of each read's ends: sound for reads of at
            // most a page)
            debug_assert!(
                u64::from(n) <= smc::page_size(),
                "a read of {n} bytes at {a:#x}"
            );
            let mut done = 0;
            while done < n as usize {
                let k = (n as usize - done).min(buf.len());
                let want = &s.bytes[at + done..at + done + k];
                if !xcopy::copy(&mut buf[..k], a + done as u64) || buf[..k] != *want {
                    return refuse(stage::JR_BYTES);
                }
                done += k;
            }
            at += n as usize;
        }
        if self.cache.remaining() < (s.out.code.len() * 4 + cache::LOOP_ALIGN).max(256 * 1024) {
            self.replace_cache();
        }
        let live = self.stubs.list();
        for (r, k) in s.out.relocs.iter_mut().zip(ids.unwrap_or_default()) {
            r.2 = live[k];
        }
        let mut out = s.out;
        self.align_block(rip, &out);
        out.place(self.cache.cursor());
        self.ahead = s.ahead;
        if self.track_reads {
            self.dry_reads = s.reads;
            self.dry_bytes = s.bytes;
            self.dry_ec = s.ec;
            self.dry_pred = false;
            self.dry_limited = s.limited;
            self.dry_bad = false;
        }
        // (a refused round translates the same bytes again: its note must say so)
        let dropped = self.smc_dropped.get(&rip).copied();
        let Some(h) = self.publish(rip, out, None, None) else {
            self.untracked_retry = false;
            if let Some(d) = dropped {
                self.smc_dropped.insert(rip, d);
            }
            return refuse(stage::JR_PUBLISH);
        };
        // (the helper instructions are heap objects: their addresses stay when moved here)
        self.harena.extend(s.harena);
        self.smc_retries = 0;
        stage::add(stage::PUBLISHED, 1);
        stage::jit_add(stage::J_PUBLISHED);
        stage::add(stage::PUBLISH_NS, t0.elapsed().as_nanos() as u64);
        Some(h)
    }

    pub fn set_x64_ret(&mut self, addr: u64) {
        self.dormant_clear();
        // SAFETY: our data area; the slot is 8-byte aligned.
        unsafe { *(self.data.add(data::X64_RET as usize) as *mut u64) = addr };
    }

    /// Resolver for x64 sequences that stand for ARM64EC functions (see the field).
    pub fn set_x64_resolver(&mut self, f: unsafe extern "C" fn(u64) -> u64) {
        self.dormant_clear();
        self.resolver = Some(f);
    }

    /// The ARM64EC function an x64 system-call stub at `rip` stands for (with an entry thunk),
    /// so the translation calls it directly instead of raising STATUS_EMULATION_SYSCALL.
    pub(crate) fn syscall_stub_target(&self, rip: u64) -> Option<u64> {
        let f = self.resolver?;
        if !syscall_stub_shape(rip) {
            return None;
        }
        // SAFETY: ntdll's checker reads only the code at rip and its own tables.
        let ec = unsafe { f(rip) };
        if ec == 0 || ec == rip || ec & 3 != 0 || !code_readable(ec - 4) {
            return None;
        }
        // the entry-thunk offset precedes the function
        let off = i32::from_le_bytes(xcopy::read::<4>(ec - 4)?);
        if off & 1 == 0 {
            return None;
        }
        if hostscan::on() {
            // (the ARM64EC image it lies in: no block may hold an address there unrelocated)
            hostscan::note_image_of(ec);
        }
        Some(ec)
    }

    /// Is `a` native code reached through the native predicate (not a plain exit address)?
    pub(crate) fn is_native(&self, a: u64) -> bool {
        self.native.as_ref().is_some_and(|f| f(a))
    }

    pub(crate) fn is_exit(&self, a: u64) -> bool {
        self.exits.contains(&a) || self.native.as_ref().is_some_and(|f| f(a))
    }

    /// SPIN-THREADS: is `a` a poll loop's entry ([`spinwait::poll_key`] on the guest code
    /// there, decoded as `bits32` says; its key goes to the helper)? A negative answer is memoized (dropped whole past 64 K
    /// addresses); a positive one is checked again, so code replaced at a head stops calling
    /// the helper when it is translated again.
    pub(crate) fn spin_head(&mut self, a: u64, bits32: bool) -> bool {
        if self.spin_no.get(&(a >> 12)).is_some_and(|s| s.contains(&a)) {
            return false;
        }
        let key = spinwait::poll_key(a, &mut |x| spinwait::guest_inst(x, bits32));
        let yes = key.is_some();
        spinwait::set_key(a, key);
        self.spin_span = (self.spin_span.0.min(a), self.spin_span.1.max(a + 1));
        if yes {
            if self.spin_heads.insert(a) && spinwait::LOG.load(std::sync::atomic::Ordering::Relaxed)
            {
                eprintln!("vmmate-x86: spinwait: poll loop at {a:#x}");
            }
        } else {
            self.spin_heads.remove(&a);
            if self.spin_no_len >= 1 << 16 {
                self.spin_no.clear();
                self.spin_no_len = 0;
            }
            if self.spin_no.entry(a >> 12).or_default().insert(a) {
                self.spin_no_len += 1;
            }
        }
        yes
    }

    /// Bytes of the current code cache in use, and how many caches were replaced so far
    /// (tests: code space must not grow without bound).
    pub fn cache_use(&self) -> (usize, usize) {
        (self.cache.used, self.retired.len())
    }

    /// Test hook: advance `cache.used` so `keep` bytes remain before overflow.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn test_pad_cache_to_remaining(&mut self, keep: usize) {
        let want = self.cache.size.saturating_sub(keep) & !3;
        if want > self.cache.used {
            self.cache.used = want;
        }
    }

    /// Test hook: host byte length of the published translation at `rip`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn test_block_host_len(&self, rip: u64) -> Option<usize> {
        self.blocks.get(&rip).map(|b| b.host_len)
    }

    pub fn stats(&self) -> Stats {
        let used = self.cache.used as u64;
        Stats {
            cache_size: self.cache.size as u64,
            cache_used: used,
            cache_peak: self.stats.cache_peak.max(used),
            ..self.stats
        }
    }

    /// The enter-frame epilogue stub to leave generated code at `pc` through: every cache starts
    /// with the same stubs, so a retired cache's epilogue is at the same offset in it.
    pub(crate) fn epilogue_for(&self, pc: usize) -> usize {
        let off = self.stubs.epilogue - self.cache.base;
        self.units
            .iter()
            .map(|u| &u.cache)
            .chain(self.retired.iter().map(|r| &r.cache))
            .find(|c| c.holds(pc))
            .map_or(self.stubs.epilogue, |c| c.base + off)
    }

    /// The guest pages block `b` can be invalidated through: its span when that is short, else
    /// its instruction pages are not enough to know (a span-wide `covers`), so it goes to
    /// `wide`; plus its native entry windows. Into `v` (cleared first); false: wide.
    fn block_pages(b: &Block, v: &mut Vec<u64>) -> bool {
        v.clear();
        let (lo, hi) = (
            b.guest_lo >> 12,
            b.guest_end.saturating_sub(1).max(b.guest_lo) >> 12,
        );
        if hi - lo >= WIDE_PAGES {
            return false;
        }
        v.extend(lo..=hi);
        for &(a, e) in b.ahead.iter() {
            for p in a >> 12..=(e - 1) >> 12 {
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
        for &d in &b.deps {
            let lo = d.saturating_sub(native::DEP_PRE);
            let hi = d.saturating_add(native::DEP_POST);
            for p in [lo >> 12, (hi - 1) >> 12] {
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
        true
    }

    fn index(&mut self, rip: u64, b: &Block) {
        let mut pages = translate::pooled(self.cfg.xlate_pool, &mut self.pages_buf);
        if Self::block_pages(b, &mut pages) {
            // a rip is indexed once (inserting a block unindexes the one it replaces), and
            // block_pages has no duplicates
            for &p in &pages {
                let e = self.by_page.entry(p).or_default();
                if e.is_empty() {
                    self.code_pages.insert(p);
                }
                e.push(rip);
            }
        } else if self.wide.insert(rip) {
            self.stats.wide_blocks += 1;
            coverage::WIDE_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        translate::unpool(self.cfg.xlate_pool, &mut self.pages_buf, pages);
        self.by_host.insert(b.host, rip);
    }

    fn unindex(&mut self, rip: u64, b: &Block) {
        if let Some(h) = &self.hits {
            h.remove(rip);
        }
        let mut pages = translate::pooled(self.cfg.xlate_pool, &mut self.pages_buf);
        if Self::block_pages(b, &mut pages) {
            for &p in &pages {
                if let Some(e) = self.by_page.get_mut(&p) {
                    e.retain(|&r| r != rip);
                    if e.is_empty() {
                        self.by_page.remove(&p);
                        self.code_pages.remove(&p);
                    }
                }
            }
        } else {
            self.wide.remove(&rip);
        }
        translate::unpool(self.cfg.xlate_pool, &mut self.pages_buf, pages);
        if self.by_host.get(&b.host) == Some(&rip) {
            self.by_host.remove(&b.host);
        }
    }

    fn clear_index(&mut self) {
        self.by_page.clear();
        self.code_pages.clear();
        self.wide.clear();
        self.by_host.clear();
    }

    /// Entries of the blocks that may cover `[addr, end)`: a superset, unsorted, with duplicates
    /// (a block is on each of its pages); callers check `covers`, then sort and dedup what is left.
    fn candidates(&self, addr: u64, end: u64) -> Vec<u64> {
        if end <= addr {
            return Vec::new();
        }
        let (lo, hi) = (addr >> 12, (end - 1) >> 12);
        let mut v: Vec<u64> = self.wide.iter().copied().collect();
        if hi - lo >= self.by_page.len() as u64 {
            // a range wider than the pages that hold code: only the code pages inside it, found
            // in order. Firefox's main process at idle (heap frees and protection changes inside
            // [code_lo, code_hi)) spent 80 % of its time collecting and sorting every block here
            for p in self.code_pages.range(lo..=hi) {
                if let Some(e) = self.by_page.get(p) {
                    v.extend_from_slice(e);
                }
            }
        } else {
            for p in lo..=hi {
                if let Some(e) = self.by_page.get(&p) {
                    v.extend_from_slice(e);
                }
            }
        }
        v
    }

    /// (block entry, guest instruction) of host `pc` in generated code.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "its caller, the wall sampler, is macOS-only")
    )]
    pub(crate) fn guest_at(&self, pc: usize) -> Option<(u64, u64)> {
        let (_, &rip) = self.by_host.range(..=pc).next_back()?;
        let b = self.blocks.get(&rip)?;
        if pc < b.host || pc >= b.host + b.host_len {
            return None;
        }
        let off = (pc - b.host) as u32;
        let g = b.bounds.iter().rev().find(|(h, _)| *h <= off)?.1;
        Some((rip, g))
    }

    /// (cause, class) of host `pc` in generated code (x86-emulator.md 10.46): its block's tag
    /// run, or the stub it lies in (`profile::cause::STUB` + the stub's id). None: no tags are
    /// recorded, or `pc` is in neither (a retired cache).
    pub fn wall_tag(&self, pc: usize) -> Option<(u8, u8)> {
        use profile::{cause, class};
        if self.wall_tags.is_empty() {
            return None;
        }
        if let Some((_, &rip)) = self.by_host.range(..=pc).next_back()
            && let Some(b) = self.blocks.get(&rip)
            && (b.host..b.host + b.host_len).contains(&pc)
        {
            return Some(match self.wall_tags.get(&rip) {
                Some((h, runs)) if *h == b.host => {
                    profile::tag_at(runs, ((pc - b.host) / 4) as u32)
                }
                _ => (cause::UNTAGGED, class::NONE),
            });
        }
        let list = self.stubs.list();
        let lo = list.iter().copied().min()?;
        if pc < lo || pc >= self.cache.base + self.stub_bytes {
            return None;
        }
        // the stub with the highest start at or below pc
        let (id, _) = list
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s <= pc)
            .max_by_key(|&(_, &s)| s)?;
        Some((cause::STUB + id as u8, class::NONE))
    }

    /// The tag runs of the block entered at `rip` (`VMMATE_X86_WALLPROF_TAGS`).
    pub fn block_tags(&self, rip: u64) -> Option<&[(u32, u8, u8)]> {
        let b = self.blocks.get(&rip)?;
        match self.wall_tags.get(&rip) {
            Some((h, runs)) if *h == b.host => Some(runs),
            _ => None,
        }
    }

    /// The blocks in the cache: (guest entry, host address, host bytes), for diagnostics.
    pub fn block_hosts(&self) -> Vec<(u64, usize, usize)> {
        self.blocks
            .iter()
            .map(|(&rip, b)| (rip, b.host, b.host_len))
            .collect()
    }

    /// (guest instructions, host bytes) of the block entered at `rip`.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "its caller, the wall sampler, is macOS-only")
    )]
    pub(crate) fn block_size(&self, rip: u64) -> Option<(usize, usize)> {
        self.blocks
            .get(&rip)
            .map(|b| (guest_insts(&b.bounds), b.host_len))
    }

    /// The guest instruction at `g` as hex bytes (empty when unreadable).
    pub(crate) fn guest_hex(&self, g: u64) -> String {
        let n = code_avail(g).min(15);
        let mut bytes = [0u8; 16];
        if n == 0 || !xcopy::copy(&mut bytes[..n], g) {
            return String::new();
        }
        let len =
            decode::decode_mode(&bytes[..n], g, self.cfg.bits32).map_or(1, |i| i.len as usize);
        let hex: Vec<String> = bytes[..len].iter().map(|b| format!("{b:#04x}")).collect();
        hex.join(",")
    }

    /// The block entered at `rip` as `.inst` lines (`// +offset samples` from `samples`, a
    /// host pc's count) with its guest instructions' bytes (`// guest` lines, as
    /// `VMMATE_X86_JIT_DUMP`'s), for the wall profiler's hot-block dump.
    pub(crate) fn dump_block(&self, rip: u64, samples: &dyn Fn(u64) -> u64) -> Option<String> {
        use std::fmt::Write as _;
        let b = self.blocks.get(&rip)?;
        let mut t = String::new();
        let _ = writeln!(
            t,
            "// block {rip:#x} -> {:#x} ({} guest insts, {} host words)",
            b.host,
            guest_insts(&b.bounds),
            b.host_len / 4
        );
        for k in 0..b.host_len / 4 {
            let pc = (b.host + 4 * k) as u64;
            // SAFETY: the block's code lies in the live code cache (this Jit's lock is held,
            // so nothing frees or rewrites it meanwhile but link patches, word-sized).
            let w = unsafe { std::ptr::read_volatile(pc as *const u32) };
            let n = samples(pc);
            if let Some(&(_, g)) = b.bounds.iter().find(|(h, _)| *h as usize == 4 * k) {
                // (code no longer readable: no bytes to show, and no line ana.py would parse)
                let hex = self.guest_hex(g);
                if hex.is_empty() {
                    let _ = writeln!(t, "// guest-unreadable {g:#x} +{:#x}", 4 * k);
                } else {
                    let _ = writeln!(t, "// guest {g:#x} +{:#x} {hex}", 4 * k);
                }
            }
            let _ = writeln!(t, ".inst {w:#010x} // +{:#x} {n}", 4 * k);
        }
        Some(t)
    }

    /// A guest fault at host `pc` inside the first pass of a deferred run of float operations
    /// after one of them produced a NaN (`acc`: the run's accumulator registers): the host
    /// address of the run's rollback, which runs it again with a check per operation, so the
    /// fault is raised with x86's NaN results in the state (x86-emulator.md 10.38); likewise
    /// the rollbacks and forward deoptimizations of x87 runs. In a live block, or in a block
    /// dropped while this thread still runs it (`dead`, this cache's or any retired cache's:
    /// its code stays in place, so its run table can be read; x86-x87-static.md, the
    /// x86-x87-f64.md open gap). Called from the signal handler on the thread that runs this
    /// Jit (no allocation).
    pub(crate) fn nan_rollback_at(&self, pc: usize, acc: [u128; 2]) -> Option<usize> {
        // (an access the alignment back-patch moved into the patch arena: its origin's row)
        let pc = self.patch_origin(pc).unwrap_or(pc);
        let live = || {
            let (_, &rip) = self.by_host.range(..=pc).next_back()?;
            let b = self.blocks.get(&rip)?;
            (pc >= b.host && pc < b.host + b.host_len).then_some((b.host, b.host_len))
        };
        let (host, len) = live().or_else(|| {
            std::iter::once(&self.dead)
                .chain(self.retired.iter().rev().map(|r| &r.dead))
                .find_map(|m| {
                    let (&host, d) = m.range(..=pc).next_back()?;
                    (pc < host + d.0).then_some((host, d.0))
                })
        })?;
        let word = |k: usize| {
            // SAFETY: word k < len / 4 of a block's code in this cache or a retired one (the
            // Jit's lock is held; a dropped block's code is never reused, and each retired
            // cache stays mapped while its `dead` map is in `self.retired`, Jit::reclaim
            // dropping both together when it unmaps it: nothing rewrites it but word-sized
            // link patches).
            unsafe { std::ptr::read_volatile((host + 4 * k) as *const u32) }
        };
        let stub = translate::rollback_for(word, len / 4, (pc - host) as u32, acc)?;
        Some(host + stub as usize)
    }

    /// Diagnostics for an invalid word executed in generated code (`VMMATE_X86_TRACE`): the
    /// blocks around host `pc` and `lr` (entry, host range, words), the cache cursor.
    pub(crate) fn invalid_word_report(&self, pc: usize, lr: usize) -> String {
        use std::fmt::Write as _;
        let mut t = String::new();
        let _ = writeln!(
            t,
            "vmmate-x86: invalid word report: pc {pc:#x} lr {lr:#x} cache {:#x}..{:#x} cursor {:#x} epoch {} flushes {}",
            self.cache.base,
            self.cache.base + self.cache.size,
            self.cache.cursor(),
            self.epoch,
            self.stats.flushes
        );
        for (what, a) in [("pc", pc), ("lr", lr)] {
            let mut it = self.by_host.range(..=a).rev();
            for (k, (&h, &rip)) in (&mut it).take(2).enumerate() {
                let Some(b) = self.blocks.get(&rip) else {
                    let _ = writeln!(
                        t,
                        "vmmate-x86:  {what}[-{k}] host {h:#x} rip {rip:#x}: no block"
                    );
                    continue;
                };
                let _ = writeln!(
                    t,
                    "vmmate-x86:  {what}[-{k}] block {rip:#x} host {:#x}..{:#x} (index {h:#x}) {} insts guest {:#x}..{:#x}",
                    b.host,
                    b.host + b.host_len,
                    guest_insts(&b.bounds),
                    b.guest_lo,
                    b.guest_end
                );
                if k == 0
                    && let Some(d) = self.dump_block(rip, &|_| 0)
                {
                    t.push_str(&d);
                }
            }
            if let Some((&h, &rip)) = self.by_host.range(a + 1..).next() {
                let _ = writeln!(t, "vmmate-x86:  {what}[+1] host {h:#x} rip {rip:#x}");
            }
        }
        if self.cache.holds(pc) {
            let lo = pc.saturating_sub(32).max(self.cache.base) & !3;
            let words: Vec<String> = (0..24)
                .map(|k| lo + 4 * k)
                .filter(|&p| self.cache.holds(p))
                .map(|p| {
                    // SAFETY: inside our live code cache (checked).
                    let w = unsafe { std::ptr::read_volatile(p as *const u32) };
                    format!("{w:08x}")
                })
                .collect();
            let _ = writeln!(t, "vmmate-x86:  words from {lo:#x}: {}", words.join(" "));
            // the 16 KiB page around pc: how much of it reads zero (a page replaced behind us)
            let page = pc & !0x3fff;
            let zeros = (0..0x1000)
                .map(|k| page + 4 * k)
                .filter(|&p| self.cache.holds(p))
                // SAFETY: inside our live code cache (checked).
                .filter(|&p| unsafe { std::ptr::read_volatile(p as *const u32) } == 0)
                .count();
            let _ = writeln!(
                t,
                "vmmate-x86:  page {page:#x}: {zeros}/4096 zero words; written up to {:#x}",
                self.cache.cursor()
            );
        }
        for a in [pc as u64, self.cache.base as u64] {
            match smc::region_at(a) {
                Some(r) => {
                    let _ = writeln!(
                        t,
                        "vmmate-x86:  vm region at {a:#x}: {:#x}..{:#x} prot {} shared {} obj {:#x}",
                        r.start, r.end, r.prot, r.shared, r.obj
                    );
                }
                None => {
                    let _ = writeln!(t, "vmmate-x86:  vm region at {a:#x}: none");
                }
            }
        }
        t
    }

    /// Guest address of the instruction whose translation contains host `pc` (fault mapping;
    /// called from the signal handler on the thread that runs this Jit).
    pub(crate) fn guest_rip_at(&self, pc: usize) -> Option<u64> {
        let (_, &rip) = self.by_host.range(..=pc).next_back()?;
        let b = self.blocks.get(&rip)?;
        if pc < b.host || pc >= b.host + b.host_len {
            return None;
        }
        let off = (pc - b.host) as u32;
        b.bounds
            .iter()
            .rev()
            .find(|(h, _)| *h <= off)
            .map(|(_, g)| *g)
    }

    /// `Config::align` (XPERF-D2PLACE, docs/designs/x86-align.md): move the cache cursor so the
    /// loop head of `out`, the block of `rip` about to be placed there, starts a 64-byte
    /// window; and remember the backward targets of its exits, loop heads when translated later.
    fn align_block(&mut self, rip: u64, out: &translate::Out) {
        if self.cfg.align == CodeAlign::Off {
            return;
        }
        if self.loop_targets.len() >= 1 << 16 {
            self.loop_targets.clear();
        }
        for &(_, g, call) in &out.slots {
            if !call && g < out.guest_end && g != rip {
                self.loop_targets.insert(g);
            }
        }
        // (a back edge to the entry through a link slot: a self-loop under tier 2)
        let head = out.loop_head.map(|h| h as usize).or_else(|| {
            (out.slots.iter().any(|&(_, g, call)| g == rip && !call)
                || self.loop_targets.contains(&rip)
                || self.cfg.align == CodeAlign::All)
                .then_some(0)
        });
        let pad = head.map_or(0, |h| self.cache.align(h) as u64);
        self.align_pending = (self.cache.cursor(), pad);
    }

    /// [`Config::cache_reclaim`]: free already-quiescent retired caches before allocating a new
    /// one ([`Self::replace_cache`], [`Self::next_unit`]). Only runs when every retired cache's
    /// epoch is already published in `SharedJit::epoch` (otherwise Dekker against a concurrent
    /// `QuietRun::enter` would not hold yet) and runs at most one look (a Round-1 epoch bump is
    /// published at unlock, as usual). Reclaimed `harena` and `dead` maps wait in
    /// `self.pending_drop` until [`JitGuard::drop`] releases the lock.
    fn reclaim_before_alloc(&mut self) {
        if !self.cfg.cache_reclaim || self.retired.is_empty() || self.owner.is_null() {
            return;
        }
        // SAFETY: `self.owner` is the `SharedJit` whose lock the caller holds.
        let published = unsafe {
            (*self.owner)
                .epoch
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        if published != self.epoch {
            return;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        self.reclaim_seen = (u64::MAX, 0);
        let mut pending = std::mem::take(&mut self.pending_drop);
        let moved = self.reclaim(&mut pending);
        self.pending_drop = pending;
        if moved {
            // every thread looks up again past the new epoch (as JitGuard::drop)
            fault::kick_all_running();
        }
    }

    /// The code cache is full: continue in a fresh one. Other threads may still be running code
    /// in the old one (or hold predicted returns into it), so it stays mapped (retired).
    fn replace_cache(&mut self) {
        if self.cfg.cache_units >= 2 {
            return self.next_unit();
        }
        self.reclaim_before_alloc();
        let live: u64 = self.blocks.values().map(|b| b.host_len as u64).sum();
        self.fallsb_prev_live = live;
        let mb = |b: u64| b as f64 / (1 << 20) as f64;
        let [f, s, o, _] = std::mem::take(&mut self.churn);
        let again = std::mem::take(&mut self.again);
        eprintln!(
            "vmmate-x86: code cache full, replaced ({} retired, {} reclaimed, {} live caches): {:.1} MB used, live blocks {:.1} MB ({}), parked {}; dropped since its start: flush {:.1} MB ({}), smc {:.1} MB ({}), other {:.1} MB ({}); translated again from the cache before: {:.1} MB ({} blocks)",
            self.retired.len() + 1,
            RECLAIMED.load(std::sync::atomic::Ordering::Relaxed),
            self.retired.len() + 2,
            mb(self.cache.used as u64),
            mb(live),
            self.blocks.len(),
            self.dormant.len(),
            mb(f.0),
            f.1,
            mb(s.0),
            s.1,
            mb(o.0),
            o.1,
            mb(again.0),
            again.1,
        );
        self.prev_rips = self.blocks.keys().copied().collect();
        // (parked blocks live in the cache that is retired here)
        self.dormant_clear();
        self.keeps = AddrMap::default();
        // Config::call_cont: the retired blocks are forgotten, so no later drop patches their
        // continuations; a predicted return into one dispatches from now on
        let patches: Vec<(usize, u32)> = self
            .blocks
            .values()
            .flat_map(|b| {
                b.conts.iter().map(|&(nop, exit)| {
                    let (p, e) = (b.host + nop as usize, b.host + exit as usize);
                    (p, a64::b_word(p, e))
                })
            })
            .collect();
        self.cache.write_each(&patches);
        self.stats.cache_peak = self.stats.cache_peak.max(self.cache.used as u64);
        self.stats.cache_replaced += 1;
        let (cache, stubs) = self.fresh_cache();
        self.stub_bytes = cache.used;
        self.stubs = stubs;
        self.set_host_slot(HostSlot::EcCall, stubs.ec_call as u64);
        let old = std::mem::replace(&mut self.cache, cache);
        let harena = std::mem::take(&mut self.harena);
        let dead = self.forget_retired_blocks();
        // (at the epoch the forget moved to)
        self.retired.push(Retired {
            cache: old,
            harena,
            dead,
            epoch: self.epoch,
            vacated: false,
        });
    }

    /// A new code cache with the stubs at its start.
    fn fresh_cache(&self) -> (CodeCache, Stubs) {
        let mut cache = CodeCache::new(self.cfg.cache_size());
        let stubs = build_stubs(
            &mut cache,
            self.cfg.inline_ec,
            self.cfg.ec_count_off,
            self.cfg.call_cont,
            self.cfg.count_ind,
            self.cfg.ec_ret_slot,
            self.cfg.native_fpcr && self.cfg.inline_ec && !self.cfg.bits32,
            (self.cfg.native_fpcr
                || self.cfg.fp_exceptions != crate::fpx::Switch::Off
                || self.cfg.afp)
                && self.cfg.inline_ec
                && !self.cfg.bits32,
            self.cfg.fp_exceptions != crate::fpx::Switch::Off,
            if self.cfg.fp_exceptions == crate::fpx::Switch::On {
                hw_enables()
            } else {
                0
            },
            self.cfg.split_lock_exact,
            self.cfg.split_dmb(),
            self.cfg.dispatch2,
            self.cfg.afp,
            self.cfg.carrier_on(),
            FpMode::of(&self.cfg),
            self.cfg.ind_probe_on(),
            self.cfg.cache_reclaim,
            self.cfg.stub_mat,
            self.cfg.bits32 && self.cfg.ic_miss_trim,
        );
        (cache, stubs)
    }

    /// [`Config::cache_units`]: the full current cache becomes the newest older unit, its
    /// blocks kept as they are; when all units are full the oldest goes first
    /// ([`Self::evict_unit`]). Then a fresh current cache.
    fn next_unit(&mut self) {
        self.reclaim_before_alloc();
        let n = (self.cfg.cache_units as usize).min(MAX_UNITS);
        let mb = |b: u64| b as f64 / (1 << 20) as f64;
        let again = std::mem::take(&mut self.again);
        let used = self.cache.used as u64;
        let mut gone = None;
        let evicted = if self.units.len() + 1 >= n {
            let old = self.units.remove(0);
            let (bytes, count, dead) = self.evict_unit(&old);
            gone = Some((old.cache, old.harena, dead));
            UNITS_EVICTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (bytes, count)
        } else {
            (0, 0)
        };
        // Only the evicted unit's blocks were dropped and will be retranslated; kept units stay
        // live in `self.blocks`.
        self.fallsb_prev_live = evicted.0;
        let [f, s, o, _] = std::mem::take(&mut self.churn);
        let live: u64 = self.blocks.values().map(|b| b.host_len as u64).sum();
        eprintln!(
            "vmmate-x86: code cache full, unit {} of {n} started ({} retired, {} reclaimed): {:.1} MB used, live blocks {:.1} MB ({}) in the units; evicted {:.1} MB ({} blocks); dropped since: flush {:.1} MB ({}), smc {:.1} MB ({}), other {:.1} MB ({}); translated again since the last eviction: {:.1} MB ({} blocks)",
            self.units.len() + 2,
            self.retired.len() + gone.is_some() as usize,
            RECLAIMED.load(std::sync::atomic::Ordering::Relaxed),
            mb(used),
            mb(live),
            self.blocks.len(),
            mb(evicted.0),
            evicted.1,
            mb(f.0),
            f.1,
            mb(s.0),
            s.1,
            mb(o.0),
            o.1,
            mb(again.0),
            again.1,
        );
        self.stats.cache_peak = self.stats.cache_peak.max(used);
        self.stats.cache_replaced += 1;
        let (cache, stubs) = self.fresh_cache();
        let stub_bytes = cache.used;
        self.stubs = stubs;
        self.set_host_slot(HostSlot::EcCall, stubs.ec_call as u64);
        let full = Unit {
            cache: std::mem::replace(&mut self.cache, cache),
            stub_bytes: std::mem::replace(&mut self.stub_bytes, stub_bytes),
            harena: std::mem::take(&mut self.harena),
        };
        self.units.push(full);
        self.t2_reset_rstub();
        // (each thread takes its lock-free entry again: the new cache's range is in it; its
        // step scratch moves to the new cache, so none is left in a unit that is evicted)
        self.epoch += 1;
        self.prelock_slots.clear();
        self.prelock_slots_epoch = self.epoch;
        self.stats.flushes += 1;
        if let Some((cache, harena, dead)) = gone {
            self.retired.push(Retired {
                cache,
                harena,
                dead,
                epoch: self.epoch,
                vacated: false,
            });
        }
    }

    /// [`Config::cache_units`]: drop every block of the oldest unit `u` (FIFO) as a drop does
    /// (links into them undone, their table entries, body words and call continuations),
    /// forget the links its slots made into the other units' blocks (a later drop of those
    /// writes nothing into `u`), and return its dropped blocks' guest maps for the retired
    /// cache's [`Retired::dead`]. Returns `(bytes, blocks, dead)`.
    fn evict_unit(&mut self, u: &Unit) -> (u64, u64, Dead) {
        let (lo, hi) = (
            u.cache.base,
            u.cache.base + u.cache.size + cache::PATCH_ARENA,
        );
        let inside = |h: usize| h >= lo && h < hi;
        let mut dead: Vec<u64> = self
            .blocks
            .iter()
            .filter(|(_, b)| inside(b.host))
            .map(|(&g, _)| g)
            .collect();
        // a region in a newer unit exits to its tier-1 head's code, which stays in this unit
        // under T1_HEAD | head (tier2::t2_install): the region goes with it
        let regions: Vec<u64> = dead
            .iter()
            .filter(|&&g| g & tier2::T1_HEAD != 0)
            .map(|&g| g & !tier2::T1_HEAD)
            .filter(|g| self.blocks.get(g).is_some_and(|b| !inside(b.host)))
            .collect();
        dead.extend(regions);
        let bytes: u64 = dead
            .iter()
            .filter_map(|g| self.blocks.get(g))
            .map(|b| b.host_len as u64)
            .sum();
        let n = dead.len() as u64;
        self.prev_rips = dead
            .iter()
            .copied()
            .filter(|&g| g & tier2::T1_HEAD == 0)
            .collect();
        // (parked blocks may lie in it)
        self.dormant_clear();
        self.keeps.retain(|_, k| !inside(k.host));
        let cause = std::mem::replace(&mut self.drop_cause, CHURN_EVICT);
        if !dead.is_empty() {
            for &g in &dead {
                self.ic_inl_tried.remove(&g);
            }
            self.drop_blocks(dead);
            self.clear_memos();
        }
        self.drop_cause = cause;
        for b in self.blocks.values_mut() {
            b.incoming.retain(|&(s, _)| !inside(s));
        }
        let mut gone = self.dead.split_off(&lo);
        let mut above = gone.split_off(&hi);
        self.dead.append(&mut above);
        self.veneers
            .retain(|&(base, th), _| base != lo && !inside(th));
        // its ARM64EC entries (a rotation keeps the table): no lookup takes one once the epoch
        // moves (Jit::reclaim empties the ones a stub still stores late)
        if self.cfg.cache_reclaim {
            self.vacate_table(lo, hi);
        }
        // a thread looping in it leaves at its next block entry (its links were undone)
        fault::kick_all_running();
        (bytes, n, gone)
    }

    /// [`Config::cache_reclaim`], at unlock after the epoch is published and a SeqCst fence:
    /// unmap each retired cache no thread can still be in, return into or predict a return into
    /// (docs/designs/x86-cache-churn.md "Reclaim, take 2"). Every way into it but a
    /// thread's own state went when it retired (its blocks left the table and the index, the
    /// links into them and veneers to them were undone, a unit's ARM64EC entries were emptied,
    /// the epoch moved, so no lock-free entry takes a thread there). A thread:
    /// - outside the run, or idle in it at a host callback, enters generated code again only
    ///   through a lookup that sees the epoch and resets its ring: it keeps nothing;
    /// - running generated code keeps every cache retired after its ring epoch
    ///   ([`Quiet::epoch`]) until it looks up under the lock (the retirement's kick sends it there
    ///   at its next block entry, and that lookup asks for another look);
    /// - in an inline native call comes back through the resume stub of the cache it made the
    ///   call from (ec_call stores it in `resume` first), then pops its return ring. The ring is
    ///   emptied here (16-byte stores, as the ring's own pops read entries), then a fence, then
    ///   the thread's state is read again: still out with the same call (`ec_parks`), its ring
    ///   pops after the resume stub's DMB see the empty entries, so only the resume stub's cache
    ///   stays; back in, it counts as running.
    ///
    /// A late ARM64EC entry into a cache (an indirect stub that read the EcCall slot before the
    /// retirement moved it, then stored the entry) may have been taken by a thread already past
    /// the cache's epoch, and overwritten since: so a cache whose threads all passed its epoch
    /// has its entries emptied and waits for one more epoch, which this returns true for (the
    /// caller publishes it and kicks); it goes at that epoch's quiescence. Looked at when the
    /// epoch moved, else at every 256th unlock.
    fn reclaim(&mut self, drop_harena: &mut Vec<DroppedHarena>) -> bool {
        use std::sync::atomic::{Ordering, fence};
        if self.reclaim_seen.0 == self.epoch && self.reclaim_seen.1 != 0 {
            self.reclaim_seen.1 -= 1;
            return false;
        }
        if in_signal_handler() {
            // (a signal handler that took the lock: no allocation, munmap or free there; the
            // next unlock outside one looks, as the epoch it saw is new)
            return false;
        }
        self.reclaim_seen = (self.epoch, 255);
        self.quiet.retain(|q| std::sync::Arc::strong_count(q) > 1);
        let newest = self.retired.iter().map(|r| r.epoch).max().unwrap_or(0);
        let (indirect, mut low, mut pins) = (self.stubs.indirect, QUIET_OUT, Vec::new());
        QUIET_READERS.fetch_add(1, Ordering::SeqCst);
        for q in &self.quiet {
            let e = q.epoch.load(Ordering::SeqCst);
            low = low.min(q.floor.load(Ordering::SeqCst));
            if e >= newest {
                // (out of the run, idle, or past every retirement)
                continue;
            }
            let c = q.cpu.load(Ordering::SeqCst);
            if c.is_null() {
                low = low.min(e);
                continue;
            }
            // SAFETY: as in Quiet::resting (read inside QUIET_READERS).
            let parks = || unsafe {
                std::sync::atomic::AtomicU32::from_ptr(&raw mut (*c).ec_parks)
                    .load(Ordering::Acquire)
            };
            // Seqlock: read ec_parks (Acquire) before the first resting(). On the thread side,
            // resume (and both late-suspend exits) writes byte 1 = 1 then DMB ISH before any
            // later park_mark increments ec_parks, and park_mark orders all prior ring pushes,
            // ec_parks and resume before entry_byte clears byte 1 (DMB ISHST, plus STLURB under
            // split_exact). Hence: (1) if n saw park k, the first resting()'s SeqCst byte load
            // cannot see park k-1's 0 (only 1 or park >= k's 0, which orders park k's ring
            // pushes before ring_scrub); (2) any wake and re-park after n bumps ec_parks, and
            // seeing that later park's cleared byte in the recheck's SeqCst load forces the
            // final Acquire parks() to observe the bumped count; (3) if the thread woke after
            // the first resting() without re-parking, fence(SeqCst) vs resume's DMB ISH
            // (Dekker) ensures either the recheck sees byte 1 = 1 or the thread's ring pops see
            // the scrubbed entries. Wrapping u32 ec_parks (2^32 full native call/return round
            // trips by one thread) inside a single reclaim window (microseconds under the Jit
            // lock) is impossible, so ec_parks stays u32 to preserve CpuState's 976-byte PE ABI.
            let n = parks();
            let Some(Some((back, c2))) = q.resting() else {
                low = low.min(e);
                continue;
            };
            if c2 != c {
                low = low.min(e).min(q.epoch.load(Ordering::SeqCst));
                continue;
            }
            let ring = q.ring.load(Ordering::SeqCst);
            #[cfg(feature = "test-hooks")]
            reclaim_hook(RECLAIM_AFTER_RESTING, c, ring);
            if ring != 0 {
                // SAFETY: the thread's ring, mapped while QUIET_READERS is held.
                unsafe { ring_scrub(ring, indirect) };
            }
            #[cfg(feature = "test-hooks")]
            reclaim_hook(RECLAIM_AFTER_SCRUB, c, ring);
            fence(Ordering::SeqCst);
            if ring != 0 && q.resting() == Some(Some((back, c))) && parks() == n {
                pins.push(back);
            } else {
                low = low.min(e).min(q.epoch.load(Ordering::SeqCst));
            }
        }
        QUIET_READERS.fetch_sub(1, Ordering::SeqCst);
        let span = |r: &Retired| {
            (
                r.cache.base,
                r.cache.base + r.cache.size + cache::PATCH_ARENA,
            )
        };
        let (free, keep): (Vec<Retired>, Vec<Retired>) = std::mem::take(&mut self.retired)
            .into_iter()
            .partition(|r| {
                let (lo, hi) = span(r);
                r.epoch <= low && !pins.iter().any(|&p| (lo..hi).contains(&p))
            });
        self.retired = keep;
        if free.is_empty() {
            RECLAIM_HELD.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut late = Vec::new();
        let mut gone = Vec::new();
        for r in free {
            let (lo, hi) = span(&r);
            // ARM64EC entries `(target, ec_call)` an indirect stub stored with this cache's
            // ec_call after its retirement emptied them (it read the EcCall slot before the
            // slot moved): each thread that could still store one kept the cache until now, so
            // none comes after this scan. But a thread already past the epoch may have taken
            // one and be in this cache's ec_call, or parked with its resume here, and the entry
            // may have been overwritten since, so finding none proves nothing: every cache
            // waits for one more epoch's quiescence after its scan, which counts such a thread
            // (its cell is older than that epoch)
            let n = self.vacate_table(lo, hi);
            if !r.vacated || n != 0 {
                if r.vacated {
                    RECLAIM_LATE.fetch_add(1, Ordering::Relaxed);
                }
                late.push(r);
            } else {
                gone.push(r);
            }
        }
        for r in &mut gone {
            // (a later cache may be mapped at the same addresses: no fault there may find
            // these blocks' guest maps or regions)
            let (lo, hi) = span(r);
            let mut pruned = self.dead.split_off(&lo);
            let mut above = pruned.split_off(&hi);
            self.dead.append(&mut above);
            self.t2_forget_range(lo, hi);
            let h = std::mem::take(&mut r.harena);
            let d = std::mem::take(&mut r.dead);
            if h.capacity() != 0 || !d.is_empty() || !pruned.is_empty() {
                drop_harena.push(DroppedHarena {
                    _harena: h,
                    _dead: d,
                    _pruned: pruned,
                });
            }
        }
        RECLAIMED.fetch_add(gone.len() as u64, Ordering::Relaxed);
        drop(gone);
        if late.is_empty() {
            return false;
        }
        self.epoch += 1;
        for mut r in late {
            r.epoch = self.epoch;
            r.vacated = true;
            self.retired.push(r);
        }
        true
    }

    /// Empty every indirect-table entry whose host lies in `[lo, hi)` (a retired cache's
    /// ARM64EC entries); returns how many there were.
    fn vacate_table(&mut self, lo: usize, hi: usize) -> usize {
        // SAFETY: our table, 16-byte aligned entries.
        let t = unsafe { self.data.add(data::TABLE as usize) } as *mut u64;
        let mut n = 0;
        for k in 0..1usize << data::TABLE_BITS {
            // SAFETY: entry k of the table.
            unsafe {
                let p = t.add(2 * k);
                if (lo..hi).contains(&(table_read(p).1 as usize)) {
                    table_vacate(p, k);
                    n += 1;
                }
            }
        }
        n
    }

    /// The blocks of the cache just retired are forgotten ([`Self::replace_cache`]); returns
    /// their guest maps for the retired cache's [`Retired::dead`].
    fn forget_retired_blocks(&mut self) -> Dead {
        // the retired blocks' guest maps (a thread still in them may fault there)
        let mut dead = std::mem::take(&mut self.dead);
        for b in self.blocks.values_mut() {
            dead.insert(
                b.host,
                (
                    b.host_len,
                    std::mem::take(&mut b.bounds),
                    std::mem::take(&mut b.states),
                    b.dead_check_end,
                ),
            );
        }
        self.t2_cache_replaced();
        self.code_lo = u64::MAX;
        self.code_hi = 0;
        self.blocks.clear();
        self.inl_copies.clear();
        self.wall_tags.clear();
        self.ic_tries.clear();
        self.ic_inl_tried.clear();
        self.clear_index();
        self.clear_bodies();
        self.clear_memos();
        // the new EcCall slot before the table's clear, also without hardware TSO; a retired
        // stub that loaded the old slot first can still store its entry after the clear, so
        // this narrows that window and does not close it
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        // SAFETY: clearing our own table (concurrent readers see a miss).
        unsafe { table_clear(self.data.add(data::TABLE as usize) as *mut u64) };
        if let Some(h) = &self.hits {
            h.clear();
        }
        self.epoch += 1;
        self.prelock_slots.clear();
        self.prelock_slots_epoch = self.epoch;
        self.stats.flushes += 1;
        // threads looping in retired code leave it at their next block entry and look their
        // code up again: only now that the table is clear, or the lock-free lookup finds the
        // retired code again and the thread goes on in it with no kick left to come (FLK2)
        fault::kick_all_running();
        dead
    }

    /// Drop every translation (setup-time only: no thread may be running generated code).
    pub fn flush(&mut self) {
        self.fallsb_prev_live = self.blocks.values().map(|b| b.host_len as u64).sum();
        self.dormant_clear();
        self.keeps = AddrMap::default();
        self.code_lo = u64::MAX;
        self.code_hi = 0;
        self.blocks.clear();
        self.inl_copies.clear();
        self.dead.clear();
        for r in &mut self.retired {
            r.dead.clear();
        }
        self.wall_tags.clear();
        self.clear_index();
        self.clear_bodies();
        self.clear_memos();
        self.harena = Vec::new();
        self.t2_flush();
        self.tierup_failed.clear();
        self.unit_heat_map.clear();
        self.ic_tries.clear();
        self.ic_inl_tried.clear();
        self.ic_inl_refused.clear();
        self.ic_deopt_meta.clear();
        let accounted = std::mem::take(&mut self.ic_deopt_slots_accounted);
        if accounted != 0 {
            IC_CALLINL_DEOPT_SLOTS_USED
                .fetch_sub(u64::from(accounted), std::sync::atomic::Ordering::Relaxed);
        }
        self.spin_heads.clear();
        self.spin_no.clear();
        self.spin_no_len = 0;
        self.spin_span = (u64::MAX, 0);
        self.cache.reset(self.stub_bytes);
        // (setup time: no thread runs their code)
        self.units.clear();
        self.veneers.clear();
        // SAFETY: clearing our own table (concurrent readers see a miss).
        unsafe { table_clear(self.data.add(data::TABLE as usize) as *mut u64) };
        if let Some(h) = &self.hits {
            h.clear();
        }
        self.epoch += 1;
        self.prelock_slots.clear();
        self.prelock_slots_epoch = self.epoch;
        self.stats.flushes += 1;
    }

    /// Guest code in `[addr, addr+len)` changed: drop overlapping translations and undo links
    /// into them.
    /// A write is about to change the page `[addr, addr+len)` ([`smc`]): drop its translations,
    /// remembering what their code looked like (to tell code rewrites from data writes).
    pub(crate) fn invalidate_written(&mut self, addr: u64, len: u64) {
        let cause = std::mem::replace(&mut self.drop_cause, CHURN_SMC);
        self.invalidate_written_inner(addr, len);
        self.drop_cause = cause;
    }

    fn invalidate_written_inner(&mut self, addr: u64, len: u64) {
        let end = addr.saturating_add(len);
        if end <= self.code_lo || addr >= self.code_hi {
            // no translation there: only the per-page state goes
            self.invalidate_blocks(addr, len, Vec::new());
            return;
        }
        if self.smc_dropped.len() > 1 << 16 {
            self.smc_dropped.clear();
        }
        let dead = self.covering(addr, end);
        for &g in &dead {
            if let Some(b) = self.blocks.get(&g) {
                self.smc_dropped.insert(g, b.hash);
            }
        }
        lockprof::lap(lockprof::SP_COVERING);
        // (Config::jitapp: what this drops is parked; nested drops, alias targets, park too)
        let parking = std::mem::replace(&mut self.parking, self.cfg.jitapp);
        self.invalidate_blocks(addr, len, dead);
        self.parking = parking;
    }

    /// Entries of the blocks covering `[addr, end)` (through the index; debug builds check it
    /// against a walk of every block).
    fn covering(&self, addr: u64, end: u64) -> Vec<u64> {
        // only the covering blocks are sorted (`wide` is in every candidate list)
        let mut dead: Vec<u64> = self
            .candidates(addr, end)
            .into_iter()
            .filter(|g| self.blocks.get(g).is_some_and(|b| b.covers(addr, end)))
            .collect();
        dead.sort_unstable();
        dead.dedup();
        #[cfg(debug_assertions)]
        {
            // the index against the linear walk it replaces
            let mut all: Vec<u64> = self
                .blocks
                .iter()
                .filter(|(_, b)| b.covers(addr, end))
                .map(|(g, _)| *g)
                .collect();
            all.sort_unstable();
            debug_assert_eq!(all, dead, "block index disagrees for [{addr:#x}, {end:#x})");
        }
        dead
    }

    /// [`Self::invalidate`] of the range [`flush_request`] gave for a flush request. The
    /// whole-process range is a flush of (NULL, 0) (a plain request's own size never has bit
    /// 63 set on the hosts' path, and a marked one lost it): the blocks it drops are counted,
    /// from the block map's size before and after (no walk).
    pub fn invalidate_flush(&mut self, addr: u64, len: u64) -> bool {
        if (addr, len) != (0, u64::MAX) {
            return self.invalidate(addr, len);
        }
        use std::sync::atomic::Ordering::Relaxed;
        let before = self.blocks.len();
        let dropped = self.invalidate(addr, len);
        let n = before.saturating_sub(self.blocks.len()) as u64;
        NULL_FLUSH_BLOCKS.fetch_add(n, Relaxed);
        NULL_FLUSH_MAX.fetch_max(n, Relaxed);
        dropped
    }

    /// Returns whether any translation was dropped.
    pub fn invalidate(&mut self, addr: u64, len: u64) -> bool {
        let cause = std::mem::replace(&mut self.drop_cause, CHURN_FLUSH);
        let dropped = self.invalidate_inner(addr, len);
        self.drop_cause = cause;
        dropped
    }

    fn invalidate_inner(&mut self, addr: u64, len: u64) -> bool {
        self.ec_rescan();
        // An empty range names no byte (FlushInstructionCache of a real address with size 0 does
        // nothing on Windows).
        if len == 0 {
            return false;
        }
        let end = addr.saturating_add(len);
        // Most notifications are about data (heap frees, protection changes): skip them
        // without walking the blocks or forgetting the predicted returns.
        let dead = if end <= self.code_lo || addr >= self.code_hi {
            Vec::new()
        } else {
            self.covering(addr, end)
        };
        let dropped = self.invalidate_blocks(addr, len, dead);
        // a view of double-mapped code may have become writable there: watch it again
        self.alias_refresh(addr, len) | dropped
    }

    /// `[addr, addr+len)` was mapped or its protection changed: the views there of shared memory
    /// that holds translated code get their writable pages write-protected ([`smc::refresh`]);
    /// code whose alias was made writable behind us is dropped. Returns whether any translation
    /// was dropped.
    pub fn alias_refresh(&mut self, addr: u64, len: u64) -> bool {
        let Some(me) = self.smc_id.filter(|_| !self.alias.is_empty()) else {
            return false;
        };
        let lost = smc::refresh(me, &mut self.alias, addr, len);
        self.drop_aliased(lost)
    }

    /// Drop the code at the (memory object, offset) pairs of `lost` (an alias of it was written,
    /// or may have been): every code page that maps those bytes.
    fn drop_aliased(&mut self, lost: Vec<(u64, u64)>) -> bool {
        let mut dropped = false;
        let ps = smc::page_size();
        for (obj, off) in lost {
            for t in self.alias.targets(obj, off) {
                let before = self.epoch;
                self.invalidate_written(t, ps);
                dropped |= self.epoch != before;
            }
        }
        dropped
    }

    /// [`Self::invalidate`] with the covering blocks already found.
    fn invalidate_blocks(&mut self, addr: u64, len: u64, mut dead: Vec<u64>) -> bool {
        // (SPIN-THREADS: the poll-loop answers for changed code are asked again; the span
        // keeps data notifications from walking the memos)
        let end = addr.saturating_add(len);
        // N1 inline-hook safety: disarm any x64-heap live guard slot whose watched window
        // overlaps `[addr, end)`, even when `dead` is empty (e.g. a tc-loaded block or a
        // protection notification before any write lands).
        let mut x64_disarmed = native::x64_heap_disarm_range(addr, end);
        // (the range's entries only, the negative memo by page: a walk of the whole 64 K memo
        // on every write to code was Octane's hottest emulator pc, under the Jit lock)
        if end > addr && addr < self.spin_span.1 && end > self.spin_span.0 {
            let dead: Vec<u64> = self.spin_heads.range(addr..end).copied().collect();
            for a in dead {
                self.spin_heads.remove(&a);
            }
            let (p0, p1) = (addr >> 12, (end - 1) >> 12);
            let pages: Vec<u64> = if p1 - p0 < self.spin_no.len() as u64 {
                (p0..=p1).filter(|p| self.spin_no.contains_key(p)).collect()
            } else {
                self.spin_no
                    .keys()
                    .copied()
                    .filter(|p| (p0..=p1).contains(p))
                    .collect()
            };
            for p in pages {
                let Some(s) = self.spin_no.get_mut(&p) else {
                    continue;
                };
                let n = s.len();
                s.retain(|&a| a < addr || a >= end);
                self.spin_no_len -= n - s.len();
                if s.is_empty() {
                    self.spin_no.remove(&p);
                }
            }
        }
        if !self.tierup_failed.is_empty() {
            let mut from = self.tierup_failed.split_off(&addr);
            self.tierup_failed
                .append(&mut from.split_off(&addr.saturating_add(len)));
        }
        if !self.unit_heat_map.is_empty() {
            let mut from = self.unit_heat_map.split_off(&addr);
            self.unit_heat_map
                .append(&mut from.split_off(&addr.saturating_add(len)));
        }
        // (`told`: the other translator must drop its code there too: its threads are kicked
        // like ours)
        let (lost, told, reset) =
            smc::forget(self.smc_id, self.smc_quiet, self.smc_drain, addr, len);
        // A host page the range covers in part (a 4 KiB notification in a 16 KiB host page)
        // loses every block when smc stopped tracking it here, or when it has no slot and is
        // writable: a block left in the rest of the page would run from a page whose writes
        // fault nowhere (SIG2: V8's jump-table slot next to a 4 KiB commit, compiled for ever).
        // Pages wholly in the range lost theirs already; the checks run only when the page
        // holds such blocks. (The host protection read here is the new one: the PE side flushes
        // only on NtProtectVirtualMemory's post notification, xtajit64.c and wowcpu.c.)
        let ps = smc::page_size();
        let end = addr.saturating_add(len);
        for p in [addr & !(ps - 1), end.saturating_sub(1) & !(ps - 1)] {
            if p >= addr && p.saturating_add(ps) <= end
                || p.saturating_add(ps) <= self.code_lo
                || p >= self.code_hi
            {
                continue;
            }
            let extra: Vec<u64> = self
                .covering(p, p.saturating_add(ps))
                .into_iter()
                .filter(|g| !dead.contains(g))
                .collect();
            if !extra.is_empty()
                && smc::strict()
                && (reset.contains(&p) || smc::untracked_writable(p))
            {
                dead.extend(extra);
                dead.sort_unstable();
            }
        }
        for &p in &reset {
            x64_disarmed |= native::x64_heap_disarm_range(p, p.saturating_add(ps));
        }
        if x64_disarmed {
            fault::kick_all_running();
        }
        lockprof::lap(lockprof::SP_FORGET);
        let dropped = self.invalidate_blocks_inner(addr, len, dead) | told | x64_disarmed;
        if lost.is_empty() {
            return dropped;
        }
        self.drop_aliased(lost) | dropped
    }

    /// Drop what the other translator of the process left for this one ([`smc::post`]: code in
    /// pages it stopped tracking). True when translations were dropped.
    pub(crate) fn smc_cross_drain(&mut self) -> bool {
        let Some(me) = self.smc_id else {
            return false;
        };
        let work = smc::take_cross(me);
        // (a drain drops only this translator's code and posts nothing back)
        let q = std::mem::replace(&mut self.smc_drain, true);
        let ps = smc::page_size();
        let mut dropped = false;
        for c in work {
            let before = self.epoch;
            match c {
                smc::Cross::Page(p) => {
                    self.invalidate(p, ps);
                }
                smc::Cross::Alias(obj, off) => {
                    self.drop_aliased(vec![(obj, off)]);
                }
                smc::Cross::All => {
                    self.invalidate(0, u64::MAX);
                }
            }
            dropped |= self.epoch != before;
        }
        self.smc_drain = q;
        dropped
    }

    fn invalidate_blocks_inner(&mut self, addr: u64, len: u64, dead: Vec<u64>) -> bool {
        // Config::jitapp: any other change to the code the parked blocks depend on (a protection
        // change, a free, a flush) forgets them (Config::park_range: those with a page in the
        // range, else all); a write fault's own drop keeps them (their bytes are compared before
        // one is revived)
        if !self.parking
            && len > 0
            && !self.dormant.is_empty()
            && addr < self.dormant_hi
            && addr.saturating_add(len) > self.dormant_lo
        {
            if self.cfg.park_range && !self.dormant_unindexed {
                self.dormant_index();
                let ps = smc::page_size();
                let lo = addr & !(ps - 1);
                let last = addr.saturating_add(len).saturating_sub(1) & !(ps - 1);
                let gone: Vec<(u64, u64)> = self
                    .dormant_pages
                    .range((lo, 0)..=(last, u64::MAX))
                    .copied()
                    .collect();
                let mut n = 0;
                for e in &gone {
                    self.dormant_pages.remove(e);
                    n += u64::from(self.dormant.remove(&e.1).is_some());
                }
                JITAPP_FORGOTTEN.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                JITAPP_FORGOTTEN_BY[self.drop_cause]
                    .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                if self.dormant.is_empty() {
                    self.dormant_clear();
                }
            } else {
                self.dormant_clear();
            }
        }
        exec::forget(addr, len);
        READABLE.forget(addr, len);
        self.images.forget_views(addr, len);
        if self.tc_on {
            tc::forget(addr, len);
        }
        self.drop_ec_entries(addr, len);
        lockprof::lap(lockprof::SP_FORGET);
        // liveness memos go when they were computed from bytes there (Config::smc_trim: also
        // when translations go, over the range's host pages: a partly notified page may be
        // left writable and untracked, smc's state is per page)
        let ps = smc::page_size();
        let (lo, hi) = (
            addr & !(ps - 1),
            addr.saturating_add(len).saturating_add(ps - 1) & !(ps - 1),
        );
        let memos = lo < self.memo_hi && hi > self.memo_lo;
        // Clear refused guarded-IC sites overlapping `[addr, addr + len)` (15-byte max x86 insn
        // width) before the `dead.is_empty()` early return so writes after cache replacement or
        // unit eviction — and interior-byte patches — do not leave stale refusals behind.
        if len > 0 && !self.ic_inl_refused.is_empty() {
            let end = addr.saturating_add(len);
            self.ic_inl_refused
                .retain(|&c| c.saturating_add(15) <= addr || c >= end);
        }
        if dead.is_empty() {
            // nothing translated there: predicted returns and the epoch stay
            if addr < self.memo_hi && addr.saturating_add(len) > self.memo_lo {
                self.clear_memos();
            }
            lockprof::lap(lockprof::SP_MEMOS);
            return false;
        }
        for &g in &dead {
            self.ic_inl_tried.remove(&g);
        }
        self.drop_blocks(dead);
        if memos || !self.cfg.smc_trim {
            self.clear_memos();
        }
        lockprof::lap(lockprof::SP_MEMOS);
        true
    }

    /// Drop the blocks of `dead` (their links undone, continuations patched, bounds to `dead`),
    /// kicking the running threads when one loops; nothing about their guest range.
    fn drop_blocks(&mut self, dead: Vec<u64>) -> bool {
        let mut kick = false;
        // Config::jitapp: the index entries go in one pass after the loop (one retain per page,
        // not one per block: quadratic in the blocks of a page), through the Jit's scratch
        // lists within their room (a block past it is unindexed alone), and the patches below
        // share one write window
        let batch = self.cfg.jitapp;
        let mut rips = std::mem::take(&mut self.unindex_rips);
        let mut pages = std::mem::take(&mut self.unindex_pages);
        let _w = batch.then(cache::WriteWindow::open);
        let mut ps = if batch {
            translate::pooled(self.cfg.xlate_pool, &mut self.pages_buf)
        } else {
            Vec::new()
        };
        let mut dead = dead.into_iter();
        let mut pending = None;
        while let Some(g) = pending.take().or_else(|| dead.next()) {
            if let Some(mut b) = self.blocks.remove(&g) {
                self.inl_count(&b.inl_big, false);
                let churn = &mut self.churn[self.drop_cause];
                churn.0 += b.host_len as u64;
                churn.1 += 1;
                if batch {
                    let paged = Self::block_pages(&b, &mut ps);
                    if paged
                        && rips.len() < rips.capacity()
                        && pages.len() + ps.len() <= pages.capacity()
                    {
                        rips.push(g);
                        pages.extend_from_slice(&ps);
                        if self.by_host.get(&b.host) == Some(&g) {
                            self.by_host.remove(&b.host);
                        }
                    } else {
                        self.unindex_one(g, paged.then_some(&ps[..]), b.host);
                    }
                } else {
                    self.unindex(g, &b);
                }
                lockprof::lap(lockprof::SP_UNINDEX);
                let t2 = self.t2_dropped(b.host);
                kick |= t2;
                if t2 {
                    pending = Some(tier2::T1_HEAD | g);
                }
                if b.unit {
                    unitrt::UNIT_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                for (slot, word) in std::mem::take(&mut b.incoming) {
                    self.cache.write(slot, &[word]);
                }
                // Config::call_cont: a return into one of its call continuations, predicted
                // by any thread's ring before the drop, now dispatches (a NOP to a B is a
                // single-word change another thread may execute concurrently)
                for &(nop, exit) in b.conts.iter() {
                    let (p, e) = (b.host + nop as usize, b.host + exit as usize);
                    self.cache.write(p, &[a64::b_word(p, e)]);
                }
                lockprof::lap(lockprof::SP_UNLINK);
                for &(slot, _) in b.ics.iter() {
                    self.ic_tries.remove(&((b.host + slot as usize) as u64));
                }
                self.table_remove(g);
                let tags = self.wall_tags.remove(&g);
                if let Some(w) = self.bodies.get(&g) {
                    w.store(0, std::sync::atomic::Ordering::Release);
                }
                kick |= b.loops;
                lockprof::lap(lockprof::SP_UNINDEX);
                // Config::jitapp: a write fault parks the block into its keep's box, in a table
                // with room for it (no allocation in its signal handler); else it goes as with
                // the switch off, its keep left for the next publish of `g` to replace (no free
                // there either)
                if batch
                    && self.parking
                    && !t2
                    && g & tier2::T1_HEAD == 0
                    && self.keeps.get(&g).is_some_and(|k| k.host == b.host)
                    && !self.dormant.contains_key(&g)
                {
                    if self.dormant.len() < DORMANT_MAX
                        && self.dormant.capacity() > self.dormant.len()
                        && let Some(mut k) = self.keeps.remove(&g)
                    {
                        k.tags = tags;
                        // (its bounds go to `dead` as with the switch off, from this frame: the
                        // insert is the drop's deepest stack, which park's frame would deepen)
                        let bounds = std::mem::take(&mut b.bounds);
                        let states = std::mem::take(&mut b.states);
                        let (host, host_len, check_end) = (b.host, b.host_len, b.dead_check_end);
                        self.park(g, b, k, &bounds);
                        self.dead
                            .insert(host, (host_len, bounds, states, check_end));
                        lockprof::lap(lockprof::SP_PARK);
                        continue;
                    }
                    JITAPP_FULL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                } else if batch && !self.parking {
                    self.keeps.remove(&g);
                }
                self.dead.insert(
                    b.host,
                    (
                        b.host_len,
                        std::mem::take(&mut b.bounds),
                        std::mem::take(&mut b.states),
                        b.dead_check_end,
                    ),
                );
                lockprof::lap(lockprof::SP_PARK);
            }
        }
        drop(_w);
        lockprof::lap(lockprof::SP_UNLINK);
        if batch {
            self.unindex_all(&mut rips, &mut pages);
        }
        self.unindex_rips = rips;
        self.unindex_pages = pages;
        if batch {
            translate::unpool(self.cfg.xlate_pool, &mut self.pages_buf, ps);
        }
        if kick {
            // a thread looping inside one of them (a block, or a tier-2 region) never passes a
            // link the drop undid: out at its next block entry (XS1: a thread spinning in
            // HotSpot's `jmp $` while the call it guards was rewritten spun on in the old code
            // for good); only now that none of them is in the table, so the kicked thread's
            // lock-free lookup misses them (Jit::t2_dropped)
            fault::kick_all_running();
        }
        lockprof::lap(lockprof::SP_KICK);
        self.epoch += 1;
        true
    }

    /// [`Config::fallsb_churn`]: `rip` translated again after a write dropped the translation
    /// there (`same`: from the same bytes), `bytes` of host code: counted against the cache,
    /// and against its page when its bytes changed.
    fn fallsb_again_at(&mut self, rip: u64, same: bool, bytes: u64) {
        if !(self.cfg.fallsb && self.cfg.fallsb_churn) {
            return;
        }
        let generation = self.stats.cache_replaced + self.stats.flushes;
        if self.fallsb_again.0 != generation {
            self.fallsb_again = (generation, 0, self.fallsb_fill);
        }
        self.fallsb_again.1 += bytes;
        if same {
            return;
        }
        let page = rip & !(smc::page_size() - 1);
        let now = coverage::TRANSLATED_BLOCKS.load(std::sync::atomic::Ordering::Relaxed);
        if self.fallsb_pages.len() >= FALLSB_PAGES_MAX && !self.fallsb_pages.contains_key(&page) {
            self.fallsb_pages
                .retain(|_, &mut (_, at, _)| now.saturating_sub(at) <= FALLSB_QUIET);
            if self.fallsb_pages.len() >= FALLSB_PAGES_MAX {
                self.fallsb_pages
                    .retain(|_, &mut (n, _, _)| n >= FALLSB_REWRITES);
            }
            // (still full: every page counts as quiet again, block shape only)
            if self.fallsb_pages.len() >= FALLSB_PAGES_MAX {
                self.fallsb_pages.clear();
                self.fallsb_ver += 1;
            }
        }
        let e = self.fallsb_pages.entry(page).or_insert((0, now, 0));
        if now.saturating_sub(e.1) > FALLSB_QUIET {
            e.0 = 0;
        }
        e.0 = e.0.saturating_add(1);
        e.1 = now;
        let n = e.0;
        if n == FALLSB_REWRITES
            || n > FALLSB_REWRITES && now.saturating_sub(e.2) >= FALLSB_QUIET / 2
        {
            e.2 = now;
            self.fallsb_ver += 1;
        }
    }

    /// [`Config::fallsb_churn`]: whether translations made again after writes hold a quarter of
    /// the current cache (past [`FALLSB_FILL_MIN`]), at each publish; a cache that replaced or
    /// flushed a churning one measures its fresh used bytes from `base`, the retired live set
    /// (its retranslation wave), and counts as churning until those fresh bytes reach `window =
    /// min(4 * fill_min, cache.size / 2)` or while `4 * again > fresh` past the floor; `base` is
    /// at most `cache.size / 2 - window`, so the carry always ends by half the cache. Once a
    /// carried cache reads as not churning it stops counting as carried, so `base` is 0 from
    /// then on in that cache, as in one that was never carried.
    fn fallsb_fill_check(&mut self) {
        let generation = self.stats.cache_replaced + self.stats.flushes;
        if self.fallsb_again.0 != generation {
            self.fallsb_again = (generation, 0, self.fallsb_fill);
        }
        let (_, again, carried) = self.fallsb_again;
        let used = self.cache.used as u64;
        let half = self.cache.size as u64 / 2;
        let window = self.fallsb_fill_min.saturating_mul(4).min(half);
        let base = if carried {
            self.fallsb_prev_live.min(half - window)
        } else {
            0
        };
        let fresh = used.saturating_sub(base);
        let fill = self.cfg.fallsb
            && self.cfg.fallsb_churn
            && (again >= self.fallsb_fill_min && again.saturating_mul(4) > fresh
                || carried && fresh < window);
        if carried && !fill {
            self.fallsb_again.2 = false;
        }
        if fill != self.fallsb_fill {
            self.fallsb_fill = fill;
            self.fallsb_ver += 1;
        }
    }

    /// [`Config::fallsb_churn`]: a superblock may form at `rip` (`image`: whether `rip` is image
    /// code, [`Self::in_image`]): its page is quiet, and `image` holds or the cache is not
    /// churning.
    pub(crate) fn fallsb_quiet(&mut self, rip: u64, image: bool) -> bool {
        if !self.cfg.fallsb_churn {
            return true;
        }
        if self.fallsb_fill && !image {
            return false;
        }
        let now = coverage::TRANSLATED_BLOCKS.load(std::sync::atomic::Ordering::Relaxed);
        self.fallsb_pages
            .get(&(rip & !(smc::page_size() - 1)))
            .is_none_or(|&(n, at, _)| n < FALLSB_REWRITES || now.saturating_sub(at) > FALLSB_QUIET)
    }

    /// Forget live_in's memos.
    fn clear_memos(&mut self) {
        // (not in a write fault's drop, where a shrink would free in its signal handler)
        if self.cfg.jitapp && !self.parking {
            // (a clear costs the table's capacity, which the first translations grew: V8's
            // write faults clear them many times a second with a few entries in each)
            shrink_clear(&mut self.live_memo);
            shrink_clear(&mut self.dry_memo);
            shrink_clear(&mut self.ahead_memo);
        } else {
            self.live_memo.clear();
            self.dry_memo.clear();
            self.ahead_memo.clear();
        }
        self.memo_lo = u64::MAX;
        self.memo_hi = 0;
    }

    /// [`Config::jitapp`]: park block `g` (just dropped by a write fault, its links undone):
    /// its host code stays as it is, unreachable, until [`Jit::revive`] finds its bytes
    /// unchanged. Its `bounds` (taken out of it) the caller puts in `dead` as with the switch
    /// off (threads still in its code fault through them); [`Jit::revive`] takes them back.
    /// Signal context: moves only, into room made at publish (the caller checked the table's).
    fn park(&mut self, g: u64, b: Block, mut k: Box<Keep>, bounds: &[(u32, u64)]) {
        for (lo, hi) in k.ends(&b, bounds) {
            self.dormant_lo = self.dormant_lo.min(lo);
            self.dormant_hi = self.dormant_hi.max(hi);
        }
        if self.cfg.park_range {
            if self.dormant_new.len() < self.dormant_new.capacity() {
                self.dormant_new.push(g);
            } else {
                self.dormant_unindexed = true;
            }
        }
        JITAPP_PARKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        k.parked = Some(b);
        self.dormant.insert(g, k);
    }

    /// [`Config::jitapp`]: forget every parked block (their host code stays dead). Frees them:
    /// never in a write fault's drop (its signal handler).
    fn dormant_clear(&mut self) {
        if self.dormant.is_empty() {
            return;
        }
        debug_assert!(!self.parking, "parked blocks freed in a write fault's drop");
        JITAPP_FORGOTTEN.fetch_add(
            self.dormant.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        JITAPP_FORGOTTEN_BY[self.drop_cause].fetch_add(
            self.dormant.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        // (clear keeps the table's room)
        self.dormant.clear();
        self.dormant_new.clear();
        self.dormant_pages.clear();
        self.dormant_unindexed = false;
        self.dormant_lo = u64::MAX;
        self.dormant_hi = 0;
    }

    /// [`Config::park_range`]: the entries parked since the last call go into
    /// `dormant_pages`, which is pruned when pairs of entries that went outnumber the parked
    /// blocks' own; then room in `dormant_new` for as many parks as the parked table has room
    /// for. Outside signal context.
    fn dormant_index(&mut self) {
        if !self.cfg.park_range {
            return;
        }
        let ps = smc::page_size();
        for &g in &self.dormant_new {
            // (one gone since, or that cannot come back without its bounds, needs no pages)
            let Some((k, b)) = self
                .dormant
                .get(&g)
                .and_then(|k| Some((k, k.parked.as_ref()?)))
            else {
                continue;
            };
            let Some((_, bounds, _, _)) = self.dead.get(&b.host) else {
                continue;
            };
            for (lo, hi) in k.ends(b, bounds) {
                let mut p = lo & !(ps - 1);
                while p < hi {
                    self.dormant_pages.insert((p, g));
                    p += ps;
                }
            }
        }
        self.dormant_new.clear();
        if self.dormant_pages.len() > 4 * (self.dormant.len() + 1024) {
            let parked = &self.dormant;
            self.dormant_pages.retain(|&(_, g)| parked.contains_key(&g));
        }
        self.dormant_new.reserve(self.dormant.capacity());
    }

    /// [`Self::unindex`] of many blocks at once: `rips` their entries, `pages` the
    /// [`Self::block_pages`] of all (their `by_host` entries went already); one pass over each
    /// page's list. Sorts in place and clears both (their room stays: no allocation or free,
    /// as in a write fault's signal handler).
    fn unindex_all(&mut self, rips: &mut Vec<u64>, pages: &mut Vec<u64>) {
        rips.sort_unstable();
        pages.sort_unstable();
        pages.dedup();
        for &p in pages.iter() {
            if let Some(e) = self.by_page.get_mut(&p) {
                e.retain(|r| rips.binary_search(r).is_err());
                if e.is_empty() {
                    self.by_page.remove(&p);
                    self.code_pages.remove(&p);
                }
            }
        }
        rips.clear();
        pages.clear();
    }

    /// [`Self::unindex`] with the pages already known.
    fn unindex_one(&mut self, rip: u64, pages: Option<&[u64]>, host: usize) {
        if let Some(h) = &self.hits {
            h.remove(rip);
        }
        match pages {
            Some(pages) => {
                for &p in pages {
                    if let Some(e) = self.by_page.get_mut(&p) {
                        e.retain(|&r| r != rip);
                        if e.is_empty() {
                            self.by_page.remove(&p);
                            self.code_pages.remove(&p);
                        }
                    }
                }
            }
            None => {
                self.wide.remove(&rip);
            }
        }
        if self.by_host.get(&host) == Some(&rip) {
            self.by_host.remove(&host);
        }
    }

    /// [`Config::jitapp`] with no mode on that compares or checks translations (the stale scan,
    /// tcdry, tc verify, the perturbation and tags checks, single-step, `check_untracked`): a
    /// block is kept at publish and revived at a miss only then. The persistent cache alone is no
    /// such mode (`track_reads`, on with it, kept x64 from ever reviving while it
    /// parked: Octane parked 66,117 blocks and revived none).
    fn jitapp_live(&self) -> bool {
        self.cfg.jitapp
            && !tcdry::on()
            && !self.cfg.stale_scan
            && !self.cfg.single_step
            && !self.check_untracked
            && self.tc_verify.is_none()
            && !hostscan::perturb_on()
            && !profile::tags_check_on()
    }

    /// [`Config::jitapp`]: the parked block of `rip` back in service, when the guest bytes it
    /// was translated from are still there: its pages are write-protected first, as a
    /// publish does them, then its runs are compared with memory (a write in between faults
    /// and waits for this lock, then drops it again). Its host code is unchanged since it was
    /// dropped but for the exits restored in its slots and its continuations' NOPs (put back
    /// here), so it runs as it did; callers link to it again as to a new block. None: no such
    /// block, or it cannot come back (it is then forgotten and `rip` translated).
    fn revive(&mut self, rip: u64) -> Option<usize> {
        if self.dormant.is_empty() || !self.jitapp_live() {
            return None;
        }
        let me = self.smc_id?;
        if self.blocks.contains_key(&rip) {
            // (translated again meanwhile through another path: the parked one is stale)
            self.dormant.remove(&rip);
            return None;
        }
        let mut k = self.dormant.remove(&rip)?;
        let mut b = k.parked.take()?;
        // (its bounds are `dead`'s while it is parked: a thread still in its code faults
        // through them; they come back with it)
        let (_, bounds, _, _) = self.dead.get(&b.host)?;
        let ends: Vec<u64> = bounds
            .iter()
            .flat_map(|&(_, g)| [g, g + 15])
            .chain(
                k.runs
                    .iter()
                    .flat_map(|&(a, n)| [a, a + u64::from(n.max(1)) - 1]),
            )
            .collect();
        smc::note_translation(rip, true);
        let mask = !(smc::page_size() - 1);
        let mut last = u64::MAX;
        let mut untracked = false;
        for &a in &ends {
            if a & mask != last {
                last = a & mask;
                smc::protect(me, &mut self.alias, a, a + 1);
                untracked |= smc::untracked_writable(a) || smc::given_up(a);
            }
        }
        for &d in &b.deps {
            let lo = d.saturating_sub(native::DEP_PRE);
            let hi = d.saturating_add(native::DEP_POST);
            smc::protect(me, &mut self.alias, lo, lo + 1);
            smc::protect(me, &mut self.alias, hi - 1, hi);
        }
        if untracked {
            JITAPP_REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        if !k.matches() {
            JITAPP_STALE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        self.x64_heap_rearm_deps(&b.deps);
        // (only now: a refused block's fresh translation compares its hash with this entry)
        self.smc_dropped.remove(&rip);
        let host = b.host;
        // (a NOP and the B to its exit are both single-word instructions another thread
        // still inside the old code may execute concurrently)
        for &(nop, _) in b.conts.iter() {
            self.cache.write(host + nop as usize, &[a64::NOP]);
        }
        if let Some((_, bounds, states, _)) = self.dead.remove(&host) {
            b.bounds = bounds;
            b.states = states;
        }
        self.code_lo = self.code_lo.min(b.guest_lo);
        self.code_hi = self.code_hi.max(b.guest_end);
        for &d in &b.deps {
            let lo = d.saturating_sub(native::DEP_PRE);
            let hi = d.saturating_add(native::DEP_POST);
            self.code_lo = self.code_lo.min(lo);
            self.code_hi = self.code_hi.max(hi);
        }
        for &(a, e) in b.ahead.iter() {
            self.code_lo = self.code_lo.min(a);
            self.code_hi = self.code_hi.max(e);
        }
        let body = k.body;
        if let Some(t) = k.tags.take() {
            self.wall_tags.insert(rip, t);
        }
        if let Some(off) = body {
            let slot = self.body_slot(rip);
            // SAFETY: body_slot returns the address of a leaked AtomicU64.
            unsafe { &*(slot as *const std::sync::atomic::AtomicU64) }.store(
                (host + off as usize) as u64,
                std::sync::atomic::Ordering::Release,
            );
        }
        self.index(rip, &b);
        self.inl_count(&b.inl_big, true);
        self.blocks.insert(rip, b);
        self.keeps.insert(rip, k);
        self.dormant.reserve(self.keeps.len().min(DORMANT_MAX));
        self.dormant_index();
        if !self.publish_untabled {
            self.table_insert(rip, host);
        }
        JITAPP_REVIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(host)
    }

    /// Forget the reads recorded for a translation (with `track_reads`): before one starts, and
    /// when a function unit's is given up for a block (translate.rs).
    pub(crate) fn dry_reset(&mut self) {
        if self.track_reads {
            self.dry_reads.clear();
            self.dry_pred = false;
            self.dry_limited = false;
            self.dry_bytes.clear();
            self.dry_ec.clear();
            self.dry_bad = false;
        }
    }

    /// Record a guest read of the translation in progress (with `track_reads`): its address and
    /// the bytes as read.
    pub(crate) fn read_note(&mut self, addr: u64, bytes: &[u8]) {
        self.dry_reads.push((addr, bytes.len() as u32));
        self.dry_bytes.extend_from_slice(bytes);
    }

    /// [`Jit::read_note`] of bytes the translation checked through another copy (a native
    /// entry window): copied again now; one that cannot be read makes it uncacheable.
    pub(crate) fn read_note_copy(&mut self, addr: u64, len: usize) {
        let mut b = [0u8; 32];
        if len <= b.len() && code_avail(addr) >= len.min(15) && xcopy::copy(&mut b[..len], addr) {
            self.read_note(addr, &b[..len]);
        } else {
            self.dry_bad = true;
        }
    }

    fn table_slot(&self, guest: u64) -> *mut u64 {
        // SAFETY: index is masked to the table size.
        unsafe { self.data.add(data::TABLE as usize + table_hash(guest) * 16) as *mut u64 }
    }

    /// [`JitThread::put_back`]: `rip`'s block, found at `host` in the hit index, back into the
    /// table, if it is still `rip`'s current block (a drop or replacement since: nothing).
    fn table_put_back(&mut self, rip: u64, host: usize) {
        if rip & tier2::T1_HEAD == 0 && self.blocks.get(&rip).is_some_and(|b| b.host == host) {
            self.table_insert(rip, host);
        }
    }

    fn table_insert(&mut self, guest: u64, host: usize) {
        let p = self.table_slot(guest);
        // SAFETY: p points at a 16-byte entry of our table.
        unsafe { table_store(p, guest, host as u64) };
        // (a block's own entry, its code complete: not an ARM64EC target's ec_call)
        if let Some(h) = &self.hits {
            if self.blocks.get(&guest).is_some_and(|b| b.host == host) {
                h.insert(guest, host);
            } else {
                h.remove(guest);
            }
        }
    }

    /// The hit index threads may read without the lock, or null: off, or in a mode in which
    /// the dispatcher must see every entry ([`Config::lockfree_hits`]).
    fn hits_for_threads(&self) -> *const hitindex::HitIndex {
        match &self.hits {
            Some(h) if self.cfg.lockfree_hits && !self.cfg.stale_scan && !self.cfg.single_step => {
                &**h
            }
            _ => std::ptr::null(),
        }
    }

    /// ARM64EC code in `[addr, addr+len)` may go away (an unmapped image): drop the table
    /// entries the indirect stub made for it (host = ec_call). Only ranges with EC pages
    /// (still marked: the unmap notification comes first) cost a table scan.
    ///
    /// Because the bitmap still marks the pages, a racing indirect call may enter one of these
    /// targets again after the scan, and once the range holds other (x64) code that entry
    /// would send it to ec_call. So the range stays pending ([`Jit::ec_pending`]) and is
    /// scanned once more when the bitmap no longer marks it ([`Jit::ec_rescan`]: on the next
    /// invalidation or dispatcher lookup; new code there is loaded through protection changes,
    /// which invalidate).
    fn drop_ec_entries(&mut self, addr: u64, len: u64) {
        self.ec_rescan();
        let map = self.ec_map();
        if map == 0 || len == 0 {
            return;
        }
        let end = addr.saturating_add(len);
        let (p0, p1) = (addr >> 12, (end.min(1 << 47) + 0xfff) >> 12);
        // (a range too wide to look at page by page is scanned, but not kept pending)
        let probe = if p1 > p0 && p1 - p0 <= 1 << 18 {
            match (p0..p1).find(|&p| ec_page(map, p << 12)) {
                Some(p) => Some(p << 12),
                None => return,
            }
        } else {
            None
        };
        self.ec_scan(addr, end, map);
        if let Some(probe) = probe {
            if self.ec_pending.len() >= 64 {
                // (bounded: many unmaps pending at once merge into one wide range)
                let (lo, hi) = self
                    .ec_pending
                    .iter()
                    .fold((addr, end), |(lo, hi), r| (lo.min(r.0), hi.max(r.1)));
                self.ec_pending.clear();
                self.ec_pending.push((lo, hi, probe));
            } else {
                self.ec_pending.push((addr, end, probe));
            }
        }
    }

    /// The process's ARM64EC code bitmap (0: none).
    pub(crate) fn ec_map(&self) -> u64 {
        // SAFETY: our data area.
        unsafe { *(self.data.add(data::EC_MAP as usize) as *const u64) }
    }

    /// Empty the table entries whose key lies in `[addr, end)` on a page the bitmap at `map`
    /// marks, or with `map` 0 every entry there (the bitmap no longer tells the stub's ARM64EC
    /// entries apart; a block entry dropped with them is put back by the dispatcher's next
    /// lookup).
    fn ec_scan(&mut self, addr: u64, end: u64, map: u64) {
        for h in 0..1usize << data::TABLE_BITS {
            // SAFETY: entry h of our table.
            unsafe {
                let p = self.data.add(data::TABLE as usize + h * 16) as *mut u64;
                let key = std::sync::atomic::AtomicU64::from_ptr(p)
                    .load(std::sync::atomic::Ordering::Relaxed);
                if key >= addr && key < end && (map == 0 || ec_page(map, key)) {
                    table_vacate(p, h);
                }
            }
        }
    }

    /// Scan again the unmapped ranges whose pages the EC bitmap no longer marks
    /// ([`Jit::drop_ec_entries`]): the stub cannot enter targets there any more.
    fn ec_rescan(&mut self) {
        if self.ec_pending.is_empty() {
            return;
        }
        let map = self.ec_map();
        let mut k = 0;
        while k < self.ec_pending.len() {
            let (addr, end, probe) = self.ec_pending[k];
            if map != 0 && ec_page(map, probe) {
                k += 1;
                continue;
            }
            self.ec_pending.swap_remove(k);
            self.ec_scan(addr, end, 0);
        }
    }

    fn table_remove(&mut self, guest: u64) {
        if let Some(h) = &self.hits {
            h.remove(guest);
        }
        let p = self.table_slot(guest);
        // SAFETY: as above.
        unsafe {
            let k = std::sync::atomic::AtomicU64::from_ptr(p);
            if k.load(std::sync::atomic::Ordering::Relaxed) == guest {
                table_vacate(p, table_hash(guest));
            }
        }
    }

    /// The instruction at `rip` alone as a block (the trap flag), pushed but not published (no
    /// table, index or link refers to it; a fault in it reports `cpu.rip`, the block's entry,
    /// which is the instruction's). Err as [`Jit::lookup`]'s translation: a page to verify,
    /// or None.
    fn compile_single(
        &mut self,
        rip: u64,
        scratch: &mut Option<(usize, usize)>,
        hinst: &mut Option<Box<HInst>>,
        code64: bool,
    ) -> Result<usize, Option<u64>> {
        if self.cache.remaining() < 256 * 1024 {
            self.replace_cache();
        }
        let saved = self.cfg;
        self.cfg.max_block_insts = 1;
        self.cfg.thread_jumps = false;
        self.cfg.direct_native = false;
        self.cfg.inline_ec = false;
        self.cfg.link = false;
        self.cfg.single_step = true;
        self.cfg.prelock = false;
        // (64-bit code's liveness never mixes with 32-bit code's at the same address)
        let memo32 = code64.then(|| {
            (
                std::mem::take(&mut self.live_memo),
                std::mem::take(&mut self.ahead_memo),
            )
        });
        if code64 {
            // a WoW64 thread's 64-bit code: decoded and translated as x64 code
            self.cfg.bits32 = false;
        }
        self.step_hinst = hinst;
        let r = translate::translate(self, rip);
        self.step_hinst = std::ptr::null_mut();
        self.cfg = saved;
        if let Some((m, a)) = memo32 {
            self.live_memo = m;
            self.ahead_memo = a;
        }
        // (a single-step block is never published: nothing keeps what it looked at)
        self.ahead.clear();
        if self.track_reads {
            // (never cached: what it read is not kept)
            self.dry_reads.clear();
            self.dry_bytes.clear();
            self.dry_ec.clear();
        }
        let Ok(mut out) = r else {
            return Err(self.need_verify.take());
        };
        // the thread's scratch block in the current cache contents (the flush count tells:
        // a replacement or a flush, which reuses the cache's space, makes a new one),
        // overwritten by every step: nothing refers to a single-step block (no table, index,
        // link, ring entry or body word), and only its own thread runs it
        let key = self.stats.flushes as usize;
        if scratch.is_none_or(|(k, _)| k != key) {
            let at = self
                .cache
                .push(&[0xd420_0000u32; SCRATCH_WORDS + SCRATCH_STUB]);
            *scratch = Some((key, at));
        }
        let (_, at) = scratch.expect("scratch block");
        // (fault.rs: never back-patch inside it, its code is rewritten by every step; until the
        // step is over, `step_scratch_done`)
        if let Some(b) = block() {
            b.step_scratch.set((at, at + 4 * SCRATCH_WORDS));
        }
        let fits = out.code.len() <= SCRATCH_WORDS;
        let at = if fits { at } else { self.cache.cursor() };
        out.place(at);
        let mut rb = std::mem::take(&mut out.relocs);
        rb.clear();
        self.reloc_buf = rb;
        if fits {
            self.cache.write(at, &out.code);
            Ok(at)
        } else {
            // (an unusually long one: pushed, its space not reused)
            Ok(self.cache.push(&out.code))
        }
    }

    /// Translate the block at `rip`. Err when its first instruction cannot be decoded.
    fn compile(&mut self, rip: u64) -> Result<usize, ()> {
        let t0 = std::time::Instant::now();
        let r = self.compile_inner(rip);
        let ns = t0.elapsed().as_nanos() as u64;
        self.stats.compile_ns += ns;
        self.stats.compiled += r.is_ok() as u64;
        if r.is_ok() {
            ahead::compiled(rip, ns);
        }
        lockprof::compiled(ns);
        coverage::COMPILE_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
        r
    }

    /// [`Jit::compile`] with the guest registers at the block's entry known (`pred_gpr`:
    /// `call reg` / `call [reg+x]` target predictions).
    fn compile_pred(&mut self, rip: u64, gpr: &[u64; 16]) -> Result<usize, ()> {
        self.pred_gpr = self.cfg.bits32.then_some(*gpr);
        self.pred_gpr64 = (!self.cfg.bits32 && self.cfg.x64_heap).then_some(*gpr);
        let r = self.compile(rip);
        self.pred_gpr = None;
        self.pred_gpr64 = None;
        r
    }

    /// `VMMATE_X86_TAGS_CHECK` (tests): the block at `rip` translated with cause tags off and
    /// on must be the same code word for word, but for the per-translation host addresses (its
    /// helper instructions'); a difference panics. The two bump no run counter, so a test counting
    /// runs sees the one translation that is placed (x86-emulator.md 10.46).
    #[cold]
    fn tags_check(&mut self, rip: u64) {
        translate::set_uncounted(true);
        let off = translate::translate_tagged(self, rip, false);
        let on = translate::translate_tagged(self, rip, true);
        translate::set_uncounted(false);
        self.need_verify = None;
        assert_eq!(
            off.is_ok(),
            on.is_ok(),
            "vmmate-x86: cause tags changed whether {rip:#x} translates"
        );
        let (Ok(a), Ok(b)) = (off, on) else {
            return;
        };
        let masked: std::collections::HashSet<usize> = a
            .hrelocs
            .iter()
            .flat_map(|r| (0..4).map(move |k| r.0 as usize / 4 + k))
            .collect();
        let diff = a.code.len() != b.code.len()
            || a.relocs != b.relocs
            || a.slots != b.slots
            || a.bounds != b.bounds
            || a.hrelocs != b.hrelocs
            || a.grelocs != b.grelocs
            || !a.tags.is_empty()
            || a.code
                .iter()
                .zip(&b.code)
                .enumerate()
                .any(|(k, (x, y))| x != y && !masked.contains(&k));
        assert!(
            !diff,
            "vmmate-x86: cause tags changed the translation of {rip:#x} ({} vs {} words)",
            a.code.len(),
            b.code.len()
        );
        profile::tags_check_note(&b.tags, b.code.len() as u32);
    }

    /// `VMMATE_X86_STATEMAP_CHECK` (tests, TIER3 WP-A): the block at `rip` translated with
    /// [`Config::statemap`] off and on, and under `fault_flags` without records and with the
    /// test hook's (`Config::statemap_shadow`: a record at every producer, the construction rule
    /// checked), must be the same code word for word but for the per-translation host addresses
    /// (masked as in [`Self::tags_check`]). None of them is placed or counted.
    #[cold]
    fn statemap_check(&mut self, rip: u64) {
        let was = self.cfg;
        // (FLAGS2, YWB and MMXR off in every arm: they are the code STATEMAP's records let change)
        let off = Config {
            statemap: false,
            statemap_shadow: false,
            flags2: false,
            ywb: false,
            mmxr: false,
            // (no arm with a tier-2 function counter: one arm has tier 2 off)
            tier2_func: false,
            ..was
        };
        let ff = Config {
            fault_flags: true,
            tier2: 0,
            x64_flags_calls: true,
            ..off
        };
        // (ff flips fault_flags and x64_flags_calls, which live_in depends on: isolate the
        // liveness memos across pairs and restore was's afterwards, as single_step does)
        let saved_memo = (
            std::mem::take(&mut self.live_memo),
            std::mem::take(&mut self.ahead_memo),
        );
        translate::set_uncounted(true);
        let mut pairs = Vec::with_capacity(2);
        for (a, b) in [
            (
                off,
                Config {
                    statemap: true,
                    ..off
                },
            ),
            (
                ff,
                Config {
                    statemap: true,
                    statemap_shadow: true,
                    ..ff
                },
            ),
        ] {
            self.live_memo.clear();
            self.ahead_memo.clear();
            self.cfg = a;
            let x = translate::translate(self, rip);
            self.cfg = b;
            let y = translate::translate(self, rip);
            pairs.push((x, y));
        }
        self.cfg = was;
        (self.live_memo, self.ahead_memo) = saved_memo;
        translate::set_uncounted(false);
        self.need_verify = None;
        for (k, (x, y)) in pairs.into_iter().enumerate() {
            assert_eq!(
                x.is_ok(),
                y.is_ok(),
                "vmmate-x86: STATEMAP changed whether {rip:#x} translates (pair {k})"
            );
            let (Ok(a), Ok(b)) = (x, y) else {
                continue;
            };
            let masked: std::collections::HashSet<usize> = a
                .hrelocs
                .iter()
                .flat_map(|r| (0..4).map(move |k| r.0 as usize / 4 + k))
                .collect();
            let diff = a.code.len() != b.code.len()
                || a.relocs != b.relocs
                || a.slots != b.slots
                || a.hrelocs != b.hrelocs
                || a.grelocs != b.grelocs
                || (k == 0 && a.bounds != b.bounds)
                || a.code
                    .iter()
                    .zip(&b.code)
                    .enumerate()
                    .any(|(i, (x, y))| x != y && !masked.contains(&i));
            assert!(
                !diff,
                "vmmate-x86: STATEMAP changed the translation of {rip:#x} (pair {k}: {} vs {} words)",
                a.code.len(),
                b.code.len()
            );
        }
        statemap::STATEMAP_CHECKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Tests (XPERF-JITAPP): the block at `rip` translated with [`Config::jitapp`] off and on
    /// is the same code word for word, but for the per-translation host values (masked as in
    /// [`Self::tags_check`]). Neither translation is placed or counted.
    #[doc(hidden)]
    pub fn jitapp_same_code(&mut self, rip: u64) -> bool {
        let was = self.cfg.jitapp;
        translate::set_uncounted(true);
        self.cfg.jitapp = false;
        let off = translate::translate(self, rip);
        self.cfg.jitapp = true;
        let on = translate::translate(self, rip);
        self.cfg.jitapp = was;
        translate::set_uncounted(false);
        self.need_verify = None;
        let (a, b) = match (off, on) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(()), Err(())) => return true,
            _ => return false,
        };
        let masked: std::collections::HashSet<usize> = a
            .hrelocs
            .iter()
            .flat_map(|r| (0..4).map(move |k| r.0 as usize / 4 + k))
            .collect();
        a.code.len() == b.code.len()
            && a.relocs == b.relocs
            && a.slots == b.slots
            && a.bounds == b.bounds
            && a.hrelocs == b.hrelocs
            && a.grelocs == b.grelocs
            && a.hashed == b.hashed
            && a.hash == b.hash
            && a.code
                .iter()
                .zip(&b.code)
                .enumerate()
                .all(|(k, (x, y))| x == y || masked.contains(&k))
    }

    /// Minimum free cache bytes [`Self::compile_inner`] requires before translating, below
    /// which it replaces the cache.
    fn compile_min_rem(&self) -> usize {
        // A unit can emit up to `unit::host_reach()` bytes plus alignment padding;
        // replace the cache before translating when the cache is large enough (`>= 8 * reach`,
        // which covers both default sizes: 64 MiB and 128 MiB). Small caches (e.g. 4 MiB) keep the
        // 256 KiB floor so eager replacement does not fire at 2/3 full; `translate.rs` gives up
        // any unit whose finished size would not fit `cache.remaining()`.
        let reach = translate::unit::host_reach() + cache::LOOP_ALIGN;
        if self.cfg.unit_cap > 0 && self.cache.size >= 8 * reach {
            reach.max(256 * 1024)
        } else {
            256 * 1024
        }
    }

    fn compile_inner(&mut self, rip: u64) -> Result<usize, ()> {
        if self.cfg.jitapp
            && let Some(h) = self.revive(rip)
        {
            return Ok(h);
        }
        // (verify mode: the cached block this translation is compared with)
        let verify = self.tc_verify.take().filter(|c| c.rip == rip);
        if self.cache.remaining() < self.compile_min_rem() {
            self.replace_cache();
        }
        if hostscan::perturb_on() {
            // the same block translated twice, the second time with every per-block host value
            // moved where it is read (and its helper instructions at other addresses), before
            // either is placed
            let a = translate::translate(self, rip);
            let b = {
                // (reset even if the translation unwinds: a salted value must never reach
                // placed code)
                struct Unsalt<'a>(&'a mut Jit);
                impl Drop for Unsalt<'_> {
                    fn drop(&mut self) {
                        self.0.perturb_salt = 0;
                    }
                }
                let g = Unsalt(self);
                g.0.perturb_salt = hostscan::SALT;
                translate::translate(g.0, rip)
            };
            if let (Ok(a), Ok(b)) = (a, b) {
                let mut masked: Vec<usize> = a.relocs.iter().map(|r| r.0 as usize / 4).collect();
                for r in &a.hrelocs {
                    masked.extend((0..4).map(|k| r.0 as usize / 4 + k));
                }
                hostscan::perturb_compare(rip, &a.code, &b.code, &masked, a.hrelocs == b.hrelocs);
            }
            self.need_verify = None;
        }
        if profile::tags_check_on()
            && !self.track_reads
            && MUTATE.load(std::sync::atomic::Ordering::Relaxed) == 0
        {
            self.tags_check(rip);
        }
        if statemap::check_mode_on()
            && !self.track_reads
            && MUTATE.load(std::sync::atomic::Ordering::Relaxed) == 0
        {
            self.statemap_check(rip);
        }
        // (verify mode with a tier-3 switch on: the cache holds canonical blocks, so the compare
        // is with a canonical translation, made first: the live one's look-ahead and reads stay)
        let canon = match &verify {
            Some(_) if unitrt::tier3_on(&self.cfg) => Some(self.canonical_translate(rip)),
            _ => None,
        };
        let t0 = std::time::Instant::now();
        self.ahead.clear();
        self.dry_reset();
        let dry = tcdry::on();
        // (check mode: the recorded block's pages as they are at the miss, before translating)
        let verified_before = if dry {
            tcdry::verified_before(rip)
        } else {
            None
        };
        let t0 = if dry { std::time::Instant::now() } else { t0 };
        let harena0 = self.harena.len();
        let Ok(mut out) = translate::translate(self, rip) else {
            self.harena.truncate(harena0);
            return Err(());
        };
        #[cfg(feature = "test-hooks")]
        self.unit_test_mark(rip, &mut out);
        if dry {
            let ns = t0.elapsed().as_nanos() as u64;
            let reads = std::mem::take(&mut self.dry_reads);
            let v = verified_before.unwrap_or_else(|| tcdry::verified(&reads));
            let unsaved = self.dry_pred
                || out.region
                || out.unit
                || self.ic_inl_hint.is_some()
                || unitrt::has_records(&out)
                || unitrt::tier3_on(&self.cfg);
            tcdry::on_translate(self, rip, &reads, unsaved, ns, v);
            self.dry_reads = reads;
        }
        self.align_block(rip, &out);
        let at = self.cache.cursor();
        out.place(at);
        if let Some(c) = &verify {
            match canon {
                Some(Some((mut k, pred, limited))) if !k.region && !pred && !self.dry_pred => {
                    k.place(at);
                    tc::compare(self, c, &k, at, limited);
                }
                _ if canon.is_none()
                    && !(self.dry_pred || out.region || out.unit || unitrt::has_records(&out)) =>
                {
                    tc::compare(self, c, &out, at, self.dry_limited);
                }
                // (a register-predicted direct call, a tier-1 local region, a unit or a block
                // with state records: such blocks are never cached)
                _ => {
                    tc::VERIFY_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        if hostscan::on() {
            let allowed: Vec<u32> = out.hrelocs.iter().map(|r| r.0).collect();
            let d = self.data as u64;
            // the relocatable heap objects that stay put within a process (as ranges: a value
            // derived from one, aux + 4, is caught too; the hosts' binding tables and the
            // ARM64EC images of system-call targets are registered with hostscan)
            let mut heap: Vec<(u64, u64)> = Vec::new();
            for w in self.bodies.values() {
                let a = *w as *const std::sync::atomic::AtomicU64 as u64;
                heap.push((a, a + 8));
            }
            if let Some(h) = native::HEAP_T0.get() {
                // HeapT0's tables (process-wide: data-area slots, never immediates)
                heap.push((h.spanmap, h.spanmap + (4 << 16)));
                heap.push((h.classes, h.classes + 16 * 16));
                if h.gens != 0 {
                    // (every heap's record: nheap's MAX_HEAPS is 4096)
                    heap.push((h.gens, h.gens + 4096 * h.gen_stride.max(4) as u64));
                }
            }
            for nb in self.natives.values() {
                if nb.aux != 0 {
                    heap.push((nb.aux, nb.aux + 8));
                }
                if let Some(f) = nb.f {
                    let f = f as usize as u64;
                    heap.push((f, f + 4));
                }
            }
            hostscan::scan(rip, &out.code, &allowed, (d, d + data::SIZE as u64), &heap);
        }
        coverage::TRANSLATE_NS.fetch_add(
            t0.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let tp = lockprof::part(lockprof::TRANSLATE, lockprof::on().then_some(t0));
        match self.publish(rip, out, tp, None) {
            Some(h) => {
                self.smc_retries = 0;
                Ok(h)
            }
            None if std::mem::take(&mut self.untracked_retry) => {
                self.harena.truncate(harena0);
                // a page of it writable with no slot (`publish`): once more, with the entry check
                self.check_untracked = true;
                self.tc_verify = verify;
                let r = self.compile_inner(rip);
                self.check_untracked = false;
                r
            }
            None => {
                self.harena.truncate(harena0);
                // the code changed while it was translated (`publish`): once more, now that its
                // pages are protected (a writer faults and waits for this lock); after a few
                // rounds (pages we do not track) published as read. Verify mode compares the
                // translation that is published too.
                self.smc_retries += 1;
                if self.smc_retries >= 3 {
                    self.publish_unchecked = true;
                    // (a page given up and taken back over and over: checked, so publish
                    // takes it)
                    self.check_all = self.cfg.given_up_checks;
                }
                self.tc_verify = verify;
                let r = self.compile_inner(rip);
                // (also when that round failed before `publish`: never left for another block)
                self.smc_retries = 0;
                self.publish_unchecked = false;
                self.check_all = false;
                r
            }
        }
    }

    /// After a cached block was loaded: its direct successors from the same file too, under this
    /// hold (at most `VMMATE_X86_TC_GROUP` of them, default 64; 0: neither successors nor
    /// pre-links; no file I/O, every check of a link-time load), then the loaded blocks' slots
    /// patched to the targets present, in any image as `Jit::link` does (pre-links, registered
    /// in `incoming` as links are). Stops before the code cache would be replaced (a
    /// replacement drops what was loaded).
    fn tc_group(&mut self, first: u64, first_slots: Slots) {
        static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let max = *MAX.get_or_init(|| {
            std::env::var("VMMATE_X86_TC_GROUP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(64)
        });
        if !self.cfg.link || max == 0 {
            return;
        }
        let epoch = self.epoch;
        let mut loaded: Vec<(u64, Slots)> = vec![(first, first_slots)];
        let mut k = 0;
        // (the first block and at most `max` successors)
        while k < loaded.len() && loaded.len() <= max {
            let targets: Vec<u64> = loaded[k].1.iter().map(|s| s.1).collect();
            k += 1;
            for t in targets {
                if loaded.len() > max || self.cache.remaining() < 1 << 20 {
                    break;
                }
                if self.blocks.contains_key(&t) || self.is_exit(t) || !exec::verified(t) {
                    continue;
                }
                // (Config::prelock: visible here before its atomic-adjacent neighbours, the rest
                // of this hold would lie between the read and the exchange: left to its own miss)
                if self.cfg.prelock && !self.prelock_wants(t).is_empty() {
                    continue;
                }
                if let Some(slots) = self.tc_load_one(t) {
                    tc::GROUP_LOADED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    loaded.push((t, slots));
                }
            }
        }
        if self.epoch != epoch {
            return;
        }
        let _w = cache::WriteWindow::open();
        for (rip, slots) in &loaded {
            let Some(host) = self.blocks.get(rip).map(|b| b.host) else {
                continue;
            };
            for &(off, t, _) in slots {
                // (under tier 2 a slot back to a head not tried yet exits once first, so that
                // Jit::t2_wants sees the loop: pre-linked, a cached loop never tiered up, and
                // with a warm cache 7z ran with 0-2 regions against 23)
                if self.t2_back_edge(host + off as usize, *rip, t)
                    && !self.t2_tried(t)
                    && self.t2_head(t)
                {
                    continue;
                }
                // (a translated target: verified when translated, as in `link`)
                if let Some(th) = self.blocks.get(&t).map(|b| b.host)
                    && !self.is_exit(t)
                    && self.patch_slot(host + off as usize, t, th)
                {
                    tc::PRELINKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
    }

    /// A cached block for `rip` (x86-emulator.md 10.10, the load order): `ticket` from
    /// [`tc::precheck`] (bytes and pages checked outside the lock), else (a link) found and
    /// checked here without file I/O. The checks of the cache's own state, the relocations,
    /// then [`Jit::publish`] protects the pages and checks the bytes again before the block
    /// becomes visible. A block already present wins (callers look it up first). Verify mode:
    /// nothing is loaded; the translation that follows is compared with it.
    fn tc_try(&mut self, rip: u64, ticket: Option<tc::Ticket>) -> Option<usize> {
        let at_link = ticket.is_none();
        let mut lap = tc::Lap::new();
        let r = self.tc_try_inner(rip, ticket, tc::mode() != tc::Mode::Verify, &mut Vec::new());
        lap.total();
        if at_link && r.is_some() {
            tc::LINK_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        r
    }

    /// `group`: then load its successors too ([`Jit::tc_group`]); `slots_out`: the loaded
    /// block's link slots.
    fn tc_try_inner(
        &mut self,
        rip: u64,
        ticket: Option<tc::Ticket>,
        group: bool,
        slots_out: &mut Slots,
    ) -> Option<usize> {
        let checked = ticket.is_some();
        let t = match ticket {
            Some(t) if t.rip == rip => t,
            Some(_) => return None,
            None => tc::ticket_locked(rip)?,
        };
        if self.blocks.contains_key(&rip) {
            return None;
        }
        let file = t.file;
        let mut lap = tc::Lap::new();
        // (the record as precheck copied and verified it, else copied and verified now: what
        // is used below is only ever that private copy; a staged one is always copied)
        let rec = match (t.rec, &file) {
            (Some(r), _) => r,
            (None, Some((f, k))) => tc::record_of(f, *k)?,
            (None, None) => return None,
        };
        let v = match &file {
            Some((f, _)) => tc::view_of(f, &rec, rip)?,
            None => tc::staged_view(&rec, rip)?,
        };
        lap.at(0);
        let hrel = match tc::check_locked(self, rip, &v, !checked) {
            Ok(h) => h,
            // (a staged record waits while a binding is pending or a page is not verified;
            // anything else means it no longer stands for the code there)
            Err(tc::Refuse::Pending | tc::Refuse::Pages) if file.is_none() => return None,
            Err(_) if file.is_none() => {
                if !self.stage_publishing {
                    ahead::refused(rip);
                }
                return None;
            }
            Err(tc::Refuse::Bytes) => {
                tc::refused_bytes(&file.as_ref()?.0, rec.rva);
                return None;
            }
            Err(r) => {
                tc::refuse(r);
                return None;
            }
        };
        if tc::mode() == tc::Mode::Verify {
            let out = tc::rebuild(&v, &hrel, &self.stubs.list());
            self.tc_verify = Some(Box::new(tc::VerifyCase {
                rip,
                limited: v.limited,
                code: out.code.clone(),
                relocs: v.relocs().collect(),
                hrel,
                out,
            }));
            if file.is_none() && !self.stage_publishing {
                ahead::refused(rip);
            }
            return None;
        }
        if self.cache.remaining() < 256 * 1024 {
            self.replace_cache();
        }
        lap.at(1);
        let mut out = tc::rebuild(&v, &hrel, &self.stubs.list());
        self.align_block(rip, &out);
        out.place(self.cache.cursor());
        let boxes: Vec<Box<HInst>> = hrel.into_iter().filter_map(|h| h.3).collect();
        lap.at(2);
        let slots: Slots = v.slots().collect();
        let Some(host) = self.publish(rip, out, None, Some(&v)) else {
            if file.is_none() && !self.stage_publishing {
                ahead::refused(rip);
            }
            return None;
        };
        lap.at(3);
        // (the helper instructions are heap objects: their addresses stay when moved here)
        self.harena.extend(boxes);
        if file.is_none() {
            if !self.stage_publishing {
                ahead::used(rip);
            }
        } else {
            tc::LOADED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if group {
            self.tc_group(rip, slots);
        } else {
            *slots_out = slots;
        }
        Some(host)
    }

    /// One block of a group ([`Jit::tc_group`]): its slots when loaded.
    fn tc_load_one(&mut self, rip: u64) -> Option<Slots> {
        let mut slots = Vec::new();
        self.tc_try_inner(rip, None, false, &mut slots)?;
        Some(slots)
    }

    /// Make the placed block `out` (placed at the cache cursor) the translation of `rip`:
    /// push its code, protect its guest pages (smc), and publish it (index, table, body word).
    /// `cached`: a block from the persistent cache, whose guest bytes are checked again after
    /// the protection (None, and nothing published, when they differ); else a translation,
    /// recorded for the cache.
    fn publish(
        &mut self,
        rip: u64,
        mut out: translate::Out,
        tp: Option<std::time::Instant>,
        cached: Option<&tcfile::BlockView>,
    ) -> Option<usize> {
        // (pushed once the bytes are known to be current: a refused round leaves no dead
        // block; `out` was placed at this cursor and nothing pushes in between)
        let at = self.cache.cursor();
        let hash = out.hash;
        if out.unit {
            // (every range it holds: the index and the code bounds cover each page a write to
            // which must drop it, [`unitrt`])
            (out.guest_lo, out.guest_end) = unitrt::unit_span(&out);
        }
        let (out_lo, out_end) = (out.guest_lo, out.guest_end);
        let hook = PUBLISH_HOOK.load(std::sync::atomic::Ordering::Relaxed);
        if hook != 0 {
            // SAFETY: set by a test with this signature.
            let f: extern "C" fn(u64) = unsafe { std::mem::transmute(hook) };
            f(rip);
        }
        // a page given up since the translation began (its write fault dropped what was there,
        // this block was decoded before), or a persistent-cache block of a given-up page (made
        // without the check): translated again, with the entry check
        if self.cfg.given_up_checks
            && !self.cfg.single_step
            && !out.checked
            && out.bounds.iter().any(|&(_, g)| smc::given_up_inst(g))
        {
            GIVEN_UP_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        // writes to the guest code just read must be seen (smc): the pages of its instructions
        // (a block may continue through jumps, so not the whole [guest_lo, guest_end))
        let mut untracked = false;
        let mut again = None;
        if let Some(me) = self.smc_id {
            let dropped = self.smc_dropped.remove(&rip);
            let same = dropped.is_some_and(|h| h == hash);
            again = dropped.map(|_| same);
            smc::note_translation(rip, same);
            let mask = !(smc::page_size() - 1);
            let mut last = u64::MAX;
            // Every byte the block was translated from: its instructions' bounds, and the hashed
            // runs, which hold threaded jumps too (they emit no code and have no bound: V8's
            // jump-table slot threaded into its lazy entry in another page left the slot's page
            // unprotected, and its patch never faulted; SIG2).
            // (`untracked`: a page of the block writable with no slot, a full probe window or no
            // region: its writes fault nowhere, so the block checks its bytes at entry, SIG2)
            // A fresh translation's look-ahead runs too (a cached block's runs hold them): their
            // pages got a slot with this translator among the owners before they were read, so
            // a write there faults and drops it (Block::ahead). One given up or left writable
            // with no slot since (the look-ahead takes such pages as all live) may have changed
            // unseen: translated again, a fresh one with no look-ahead (`live_in` under
            // `smc_retries`).
            let mut runs = translate::pooled(self.cfg.xlate_pool, &mut self.pub_runs);
            match cached {
                Some(v) => runs.extend(v.runs().map(|(a, b)| (a, b.len() as u64))),
                None => runs.extend(
                    out.hashed.iter().map(|&(a, n)| (a, u64::from(n))).chain(
                        self.ahead
                            .iter()
                            .filter(|&&(a, e)| e > a)
                            .map(|&(a, e)| (a, e - a)),
                    ),
                ),
            }
            // (a cached record does not tell its look-ahead runs from threaded jumps: a run
            // outside the block's span on a given-up page refuses it, and the fresh translation
            // that follows reads no given-up page ahead; one writable with no slot makes it
            // `untracked` below, refused too)
            let lost = match cached {
                Some(_) => runs.iter().any(|&(a, n)| {
                    n > 0
                        && !(a >= out_lo && a + n <= out_end)
                        && (smc::given_up(a) || smc::given_up(a + n - 1))
                }),
                None => self.ahead.iter().filter(|&&(a, e)| e > a).any(|&(a, e)| {
                    [a, e - 1]
                        .iter()
                        .any(|&b| smc::given_up(b) || smc::untracked_writable(b))
                }),
            };
            let mut ends = translate::pooled(self.cfg.xlate_pool, &mut self.pub_ends);
            ends.extend(
                out.bounds
                    .iter()
                    .flat_map(|&(_, g)| [g, g + 15])
                    .chain(runs.iter().flat_map(|&(a, n)| [a, a + n.max(1) - 1])),
            );
            if self.cfg.xlate_pool {
                // (one WRITER section for the block's pages, each once)
                let mut pages = std::mem::take(&mut self.pub_pages);
                pages.clear();
                pages.extend_from_slice(&ends);
                smc::protect_each(me, &mut self.alias, &mut pages);
                untracked |= pages.iter().any(|&p| smc::untracked_writable(p));
                self.pub_pages = pages;
            } else {
                for &a in &ends {
                    if a & mask != last {
                        last = a & mask;
                        smc::protect(me, &mut self.alias, a, a + 1);
                        untracked |= smc::untracked_writable(a);
                    }
                }
            }
            if lost {
                AHEAD_LOST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.clear_memos();
                return None;
            }
            if out.bounds.is_empty() {
                smc::protect(me, &mut self.alias, out_lo, out_end);
                untracked |= smc::untracked_writable(out_lo)
                    || smc::untracked_writable(out_end.saturating_sub(1));
            }
            // a direct call's entry (or watched x64-heap entry/thunk): writes to its window drop
            // this block too
            for &d in &out.deps {
                let lo = d.saturating_sub(native::DEP_PRE);
                let hi = d.saturating_add(native::DEP_POST);
                smc::protect(me, &mut self.alias, lo, lo + 1);
                smc::protect(me, &mut self.alias, hi - 1, hi);
            }
            // a unit whose pages were given up, written or left untracked since it was formed:
            // a block there instead, from the next round ([`unitrt`])
            if out.unit && self.unit_publish_refusal(rip, &out, untracked).is_some() {
                // (that round translates the same bytes again: its note must say so, or the
                // page's give-up count restarts at every refusal)
                if same {
                    self.smc_dropped.insert(rip, hash);
                }
                return None;
            }
            // VMMATE_X86_UNTRACKED=1: a page of this block left without a slot, and why
            if smc::why_on() {
                let first = if out.bounds.is_empty() {
                    (!smc::tracked(out_lo)).then_some(out_lo)
                } else {
                    ends.iter().copied().find(|&a| !smc::tracked(a))
                };
                if let Some(a) = first
                    && smc::PUBLISHED_UNTRACKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        < 16
                {
                    eprintln!(
                        "vmmate-x86: smc: block {rip:#x} [{out_lo:#x}, {out_end:#x}) published with page {:#x} {}",
                        a & mask,
                        smc::why(a)
                    );
                }
            }
            translate::unpool(self.cfg.xlate_pool, &mut self.pub_runs, runs);
            translate::unpool(self.cfg.xlate_pool, &mut self.pub_ends, ends);
        }
        // Such a block checks its bytes at every entry (a loop on each pass): an unchecked one is
        // translated again with the check (`compile_inner`), a persistent-cache one (made without
        // it) refused and translated. A single-step block has no check: it runs once and goes.
        let one_shot = untracked && !out.checked;
        if one_shot && !self.cfg.single_step && !self.check_untracked {
            self.untracked_retry = cached.is_none();
            return None;
        }
        let tp = lockprof::part(lockprof::PROTECT, tp);
        if let Some(v) = cached
            && !tc::bytes_match(v)
        {
            // written between the check and the protection: never published
            tc::refuse(tc::Refuse::Bytes);
            return None;
        }
        // A translation: its bytes were read before its pages were write-protected, so a
        // write in between (another thread rewriting the code: a guest JIT reusing its
        // buffer) faulted nowhere and would leave this block stale for good. The bytes again,
        // now that writes fault: changed means translate again (`compile_inner`).
        let unchecked = std::mem::take(&mut self.publish_unchecked);
        if cached.is_none()
            && !self.owner.is_null()
            && !out.hashed.is_empty()
            && !unchecked
            && translate::rehash(&out.hashed) != Some(out.hash)
        {
            SMC_RACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        // (Config::tier2_func: the counter's slot of this process, or the countdown patched out)
        self.t2f_resolve(&mut out.code, &out.hrelocs);
        let host = self.cache.push(&out.code);
        debug_assert_eq!(host, at);
        self.ic_inl_used = out.ic_inl_used;
        if self.align_pending.0 == host {
            self.stats.align_pad += std::mem::take(&mut self.align_pending).1;
        }
        lockprof::part(lockprof::PUSH, tp);
        // (its inline caches are saved with their literals empty, x86-emulator.md 10.49; its call
        // continuations as NOPs, which a drop of the loaded block patches as it does this one's;
        // a tier-1 local region or guarded IC-inlined block is not saved: its record could not
        // carry its paths or process-specific speculative target)
        if self.tc_on && cached.is_none() && !out.region && self.ic_inl_hint.is_none() {
            let reads = std::mem::take(&mut self.dry_reads);
            let bytes = std::mem::take(&mut self.dry_bytes);
            let ec = std::mem::take(&mut self.dry_ec);
            tc::record(
                self,
                rip,
                &out,
                &out.relocs,
                tc::Reads {
                    runs: &reads,
                    bytes: &bytes,
                    ec: &ec,
                    pred: self.dry_pred,
                    limited: self.dry_limited,
                    bad: self.dry_bad,
                },
            );
            self.dry_reads = reads;
            self.dry_bytes = bytes;
            self.dry_ec = ec;
        }
        let mut r = std::mem::take(&mut out.relocs);
        r.clear();
        self.reloc_buf = r;
        // (read once: getenv takes the environment lock and scans it, per block it was a
        // visible share of pwsh's translation time)
        static DUMP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        if let Some(v) = DUMP.get_or_init(|| {
            std::env::var_os("VMMATE_X86_JIT_DUMP").map(|v| v.to_string_lossy().into_owned())
        }) && dump_wanted(v, &out.bounds)
        {
            // `.inst` lines: assemble with clang -arch arm64 and disassemble to inspect.
            // `VMMATE_X86_JIT_DUMP=<hex>[,<hex>...]`: only blocks holding one of these guest
            // instructions; each is followed by its guest instructions' bytes (`// guest`
            // lines, for llvm-mc --disassemble).
            eprintln!(
                "// block {rip:#x} -> {host:#x} ({} guest insts, {} host words)",
                out.ninsts,
                out.code.len()
            );
            for w in &out.code {
                eprintln!(".inst {w:#010x}");
            }
            for &(h, g) in &out.bounds {
                let n = code_avail(g).min(15);
                let mut bytes = [0u8; 16];
                if !xcopy::copy(&mut bytes[..n], g) {
                    continue;
                }
                let len = decode::decode_mode(&bytes[..n], g, self.cfg.bits32)
                    .map_or(1, |i| i.len as usize);
                let hex: Vec<String> = bytes[..len].iter().map(|b| format!("{b:#04x}")).collect();
                eprintln!("// guest {g:#x} +{h:#x} {}", hex.join(","));
            }
        }

        self.stats.blocks += 1;
        self.stats.guest_insts += out.ninsts as u64;
        self.stats.helper_insts += out.nhelpers as u64;
        self.stats.flags_call_blocks += out.flags_calls as u64;
        coverage::TRANSLATED_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        coverage::TRANSLATED_INSNS
            .fetch_add(out.ninsts as u64, std::sync::atomic::Ordering::Relaxed);
        coverage::TRANSLATED_HELPER_INSNS
            .fetch_add(out.nhelpers as u64, std::sync::atomic::Ordering::Relaxed);
        let host_len = out.code.len() * 4;
        self.stats.host_bytes += host_len as u64;
        if let Some(same) = again {
            self.fallsb_again_at(rip, same, host_len as u64);
        }
        self.fallsb_fill_check();
        if self.cfg.xlate_pool {
            self.code_buf = std::mem::take(&mut out.code);
        }
        let other_records = out.other_records;
        let block = Block {
            host,
            guest_lo: out.guest_lo,
            guest_end: out.guest_end,
            incoming: Vec::new(),
            host_len,
            bounds: out.bounds,
            states: std::mem::take(&mut out.states),
            deps: out.deps.clone(),
            hash,
            zone: (out.zone_entry.is_some() || !out.zone_x.is_empty()).then(|| {
                Box::new(ZoneLinks {
                    entry: out.zone_entry,
                    express: std::mem::take(&mut out.zone_x),
                })
            }),
            bcond_slots: std::mem::take(&mut out.bcond_slots).into_boxed_slice(),
            conts: std::mem::take(&mut out.conts).into_boxed_slice(),
            ics: std::mem::take(&mut out.ics).into_boxed_slice(),
            ic_skips: std::mem::take(&mut out.ic_skips).into_boxed_slice(),
            // (a unit's internal back edges are no slots a drop could undo)
            loops: out.loops || out.unit,
            pure_ret_leaf: out.pure_ret_leaf,
            ahead: {
                // a cached block's record holds what its translation's look-ahead read
                let keep = |&(a, e): &(u64, u64)| e > a && !(a >= out_lo && e <= out_end);
                let mut runs = translate::pooled(self.cfg.xlate_pool, &mut self.merge_buf);
                match cached {
                    Some(v) => {
                        runs.extend(v.runs().map(|(a, b)| (a, a + b.len() as u64)).filter(keep))
                    }
                    None => {
                        runs.extend(self.ahead.iter().copied().filter(keep));
                        if self.cfg.xlate_pool {
                            self.ahead.clear();
                        } else {
                            self.ahead = Vec::new();
                        }
                    }
                }
                let merged = merge_runs(&mut runs);
                translate::unpool(self.cfg.xlate_pool, &mut self.merge_buf, runs);
                merged
            },
            unit: out.unit,
            region: out.region,
            canon: (cached.is_some() && !self.stage_live_publish && unitrt::tier3_on(&self.cfg))
                || (self.unit_hot && !self.unit_now && !out.unit),
            cached: cached.is_some() && !self.stage_live_publish,
            inl_big: std::mem::take(&mut out.inl_big).into_boxed_slice(),
            dead_check_end: out.dead_check_end,
        };
        if out.unit {
            unitrt::UNITS_PUBLISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            unitrt::UNIT_INSTS_PUBLISHED
                .fetch_add(out.ninsts as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if self.unit_veto == Some(rip) {
            self.unit_veto = None;
        }
        let keep = if self.jitapp_live()
            && cached.is_none()
            && self.ic_inl_hint.is_none()
            && !untracked
            && !one_shot
            && !out.checked
            && !out.unit
            && !other_records
            && !block.bounds.is_empty()
            && self.smc_id.is_some()
            && smc::written(rip)
        {
            keep_of(host, &out.hashed, hash, &block.ahead, out.body)
        } else {
            None
        };
        if self.cfg.jitapp {
            // Outside signal context, what a write fault's drop must not do: free a stale keep
            // or parked block of `rip`, forget the parked blocks at the cap, and make room in the
            // table for every block it may park (a no-op while there is room)
            self.dormant.remove(&rip);
            if self.dormant.len() >= DORMANT_MAX {
                self.dormant_clear();
            }
            match keep {
                Some(k) => {
                    self.keeps.insert(rip, k);
                }
                None => {
                    self.keeps.remove(&rip);
                }
            }
            self.dormant.reserve(self.keeps.len().min(DORMANT_MAX));
            self.dormant_index();
        }
        // (compile runs only on a miss under the lock: a live block replaced here would keep
        // its incoming links and its continuations' NOPs)
        debug_assert!(!self.blocks.contains_key(&rip), "publish over a live block");
        if let Some(old) = self.blocks.remove(&rip) {
            self.inl_count(&old.inl_big, false);
            self.unindex(rip, &old);
        }
        if self.cfg.stale_scan {
            let runs: Vec<(u64, usize)> = match cached {
                Some(v) => v.runs().map(|(a, b)| (a, b.len())).collect(),
                None => out.hashed.iter().map(|&(a, n)| (a, n as usize)).collect(),
            };
            let born_stale = match cached {
                Some(v) => !tc::bytes_match(v),
                None => translate::rehash(&out.hashed) != Some(hash),
            };
            self.stale_book
                .record(rip, host, (out_lo, out_end), &runs, born_stale);
        }
        if self.prev_rips.contains(&rip) {
            self.again.0 += block.host_len as u64;
            self.again.1 += 1;
        }
        self.index(rip, &block);
        self.inl_count(&block.inl_big, true);
        self.blocks.insert(rip, block);
        if !out.tags.is_empty() {
            let tags = std::mem::take(&mut out.tags).into_boxed_slice();
            self.wall_tags.insert(rip, (host, tags));
        }
        if !self.publish_untabled {
            self.table_insert(rip, host);
        }
        if let Some(off) = out.body {
            let slot = self.body_slot(rip);
            // SAFETY: body_slot returns the address of a leaked AtomicU64.
            unsafe { &*(slot as *const std::sync::atomic::AtomicU64) }.store(
                (host + off as usize) as u64,
                std::sync::atomic::Ordering::Release,
            );
        }
        self.code_lo = self.code_lo.min(out_lo);
        self.code_hi = self.code_hi.max(out_end);
        for &d in &out.deps {
            let lo = d.saturating_sub(native::DEP_PRE);
            let hi = d.saturating_add(native::DEP_POST);
            self.code_lo = self.code_lo.min(lo);
            self.code_hi = self.code_hi.max(hi);
        }
        if let Some(b) = self.blocks.get(&rip) {
            for &(a, e) in b.ahead.iter() {
                self.code_lo = self.code_lo.min(a);
                self.code_hi = self.code_hi.max(e);
            }
        }
        if untracked && out.checked {
            smc::ENTRY_CHECKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if one_shot {
            // entered once by the caller, then translated again at its next entry; no thread
            // is inside it yet (its table entry goes before anyone saw it), so nobody is kicked
            smc::ONE_SHOT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(b) = self.blocks.get_mut(&rip) {
                b.loops = false;
            }
            self.invalidate_blocks_inner(rip, 1, vec![rip]);
        }
        if self.cfg.prelock && !self.cfg.single_step && self.prelock_record && !one_shot {
            if self.prelock_slots_epoch != self.epoch
                || self.prelock_slots.len() >= prelock::SLOTS_CAP
            {
                self.prelock_slots.clear();
                self.prelock_slots_epoch = self.epoch;
            }
            self.prelock_slots.insert(rip, (host, out.slots.clone()));
        }
        if self.cfg.xlate_pool {
            self.xscr
                .give_out(out.hashed, out.hrelocs, out.slots, out.grelocs);
        }
        Some(host)
    }

    /// Dispatcher step: the host code for `cpu.rip`, translating it if needed.
    ///
    /// # Safety
    /// Guest code at `cpu.rip` is mapped (see [`crate::Emulator::run`]).
    /// `pre`: the cache precheck of an earlier [`Step::Load`] (taken here).
    /// `prelock`: this thread's prelock group in flight ([`Config::prelock`]).
    unsafe fn lookup_prelock(
        &mut self,
        cpu: &mut CpuState,
        pre: &mut Pre,
        prelock: &mut prelock::Group,
    ) -> Step {
        self.ec_rescan();
        let rip = cpu.rip;
        if self.is_exit(rip) {
            prelock.clear();
            self.ic_ec_refresh(rip);
            return Step::Exit(Exit::Boundary(rip));
        }
        // (rip & tier2::T1_HEAD: a key, not a guest address; such a rip is not canonical)
        if let Some(h) = self
            .blocks
            .get(&rip)
            .filter(|_| rip & tier2::T1_HEAD == 0)
            .map(|b| b.host)
        {
            // An indirect-table miss for a translated block (its slot was taken by a
            // colliding block): put it back so the next lookup stays in generated code.
            prelock.clear();
            self.table_insert(rip, h);
            self.stats.dispatches += 1;
            return Step::Run(h);
        }
        if !exec::verified(rip) {
            return Step::Verify(rip);
        }
        // Config::prelock: translate nearby atomic-adjacent blocks first, one per lock hold,
        // before making X visible. Does not take `pre`.
        if self.cfg.prelock
            && !self.cfg.single_step
            && rip & tier2::T1_HEAD == 0
            && tc::mode() != tc::Mode::Verify
            && (!self.tc_load || matches!(pre, Some((r, _)) if *r == rip) || !tc::wants(rip))
        {
            if prelock.rip != rip || !prelock.done {
                let list = self.prelock_wants(rip);
                prelock.rip = rip;
                prelock.next = 0;
                prelock.done = true;
                prelock.epoch = self.epoch;
                if !list.is_empty() {
                    prelock::add(prelock::GROUPS, 1);
                }
                prelock.list = list;
            }
            while prelock.next < prelock.list.len() {
                let need = (self.compile_min_rem() * 2).max(1 << 20);
                if self.cache.remaining() < need {
                    prelock::add(prelock::CUT_SHORT, 1);
                    prelock.next = prelock.list.len();
                    break;
                }
                let t = prelock.list[prelock.next];
                prelock.next += 1;
                if !self.prelock_eligible(rip, t) {
                    prelock::add(prelock::SKIPPED, 1);
                    continue;
                }
                self.prelock_record = true;
                let loaded = self.tc_load && self.tc_load_one(t).is_some();
                if loaded {
                    prelock::add(prelock::CACHE_LOADED, 1);
                } else if self.compile(t).is_ok() {
                    prelock::add(prelock::TRANSLATED, 1);
                } else {
                    prelock::add(prelock::SKIPPED, 1);
                }
                self.prelock_record = false;
                self.need_verify = None;
                return Step::Again;
            }
        }
        let in_group = self.cfg.prelock
            && !self.cfg.single_step
            && prelock.done
            && prelock.rip == rip
            && !prelock.list.is_empty();
        let host = if self.tc_load
            && let Some(h) = match pre.take() {
                Some((r, t)) if r == rip => t.and_then(|t| {
                    self.prelock_record = in_group;
                    let h = self.tc_try(rip, Some(t));
                    self.prelock_record = false;
                    h
                }),
                _ if tc::wants(rip) => return Step::Load(rip),
                _ => None,
            } {
            h
        } else if let Some(h) = {
            self.prelock_record = in_group;
            let h = self.stage_take(rip);
            self.prelock_record = false;
            h
        } {
            h
        } else if self.stage_now
            && rip != self.stage_skip
            && !(self.cfg.jitapp && self.dormant.contains_key(&rip))
            && self.stage_view().is_some()
        {
            return Step::Stage(rip);
        } else {
            self.prelock_record = in_group;
            let r = self.compile_pred(rip, &cpu.gpr);
            self.prelock_record = false;
            match r {
                Ok(h) => h,
                Err(()) => {
                    if let Some(page) = self.need_verify.take() {
                        return Step::Verify(page);
                    }
                    prelock.clear();
                    if code_avail(rip) == 0 {
                        cpu.fault_addr = rip;
                        cpu.fault_info = crate::state::fault::EXEC;
                        return Step::Exit(Exit::Fault(Fault::PageFault));
                    }
                    // Not decodable: the interpreter raises the right fault.
                    coverage::INTERP_STEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // SAFETY: this fn's contract (guest code at `cpu.rip` is mapped) is `step`'s
                    if let Err(f) = unsafe { interp::step(cpu) } {
                        return Step::Exit(Exit::Fault(f));
                    }
                    return Step::Again;
                }
            }
        };
        if in_group {
            self.prelock_link(rip, prelock);
        }
        prelock.clear();
        self.stats.dispatches += 1;
        Step::Run(host)
    }

    #[cfg(test)]
    unsafe fn lookup(&mut self, cpu: &mut CpuState, pre: &mut Pre) -> Step {
        let mut group = prelock::Group::default();
        // SAFETY: caller's contract is `lookup_prelock`'s.
        unsafe { self.lookup_prelock(cpu, pre, &mut group) }
    }

    /// Patch the exit slot at `slot` into a direct branch to `target`'s translation, unless the
    /// translations changed since the code that exited was entered (`epoch`).
    fn link(&mut self, slot: usize, target: u64, epoch: u64, gpr: &[u64; 16]) {
        self.stats.exit_link += 1;
        if let Some((lit, skip)) = self.ic_at(slot) {
            return self.ic_fill(slot, lit, skip, target, epoch);
        }
        if !self.cfg.link || self.is_exit(target) {
            return;
        }
        if self.cfg.tier2 != 0 && self.t2_wants(slot, target, epoch) {
            return;
        }
        // a back edge's target is hot: with a tier-3 switch on it gets its tier-3 form, from a
        // cache-loaded canonical block or instead of loading one ([`unitrt`])
        let mut hot = self.back_edge(slot, target);
        // (hot-entry units only in a mapped PE image, as tier-1 regions (Jit::in_image): code a
        // JIT wrote into anonymous memory (V8, .NET) is rewritten and entered anew, and its units
        // cost x64 Octane 13 % (26,641 hot tier-ups into 18,479 units, 3.4 M guest instructions);
        // its back edges link the canonical block)
        if hot && self.unit_hot && !self.in_image(target) {
            unitrt::HOT_OFF_IMAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            hot = false;
        }
        // (Jit::set_tc_tierup off: a cache-loaded block stays canonical, and without hot-entry
        // units a hot target not translated yet loads from the cache)
        if !self.tc_tierup && !self.unit_hot {
            hot = false;
        }
        // OPT-X64: gate hot-entry unit tier-ups on `Config::unit_heat` back-edge exits
        // (mirrors tier2_heat), so 1-trip cold loops (Octane/ImageGlass) stay blocks and never
        // thrash the translation cache.
        let mut heat_hold_new = false;
        if hot
            && self.unit_hot
            && self.cfg.unit_heat > 1
            && !self.tierup_failed.contains(&target)
            && !self.t2_in_flight(target)
        {
            if self
                .blocks
                .get(&target)
                .is_some_and(|b| b.canon && (self.tc_tierup || !b.cached))
            {
                if self.unit_heat_map.len() >= UNIT_HEAT_MAX
                    && !self.unit_heat_map.contains_key(&target)
                {
                    self.unit_heat_map.clear();
                }
                let h = self.unit_heat_map.entry(target).or_insert(0);
                *h = h.saturating_add(1);
                if *h < self.cfg.unit_heat {
                    unitrt::UNIT_HEAT_WAITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
                self.unit_heat_map.remove(&target);
            } else if !self.blocks.contains_key(&target) {
                // First back-edge to an untranslated target: compile as a canonical block first
                // and leave the slot unlinked so subsequent exits count toward `unit_heat`.
                heat_hold_new = true;
                hot = false;
            }
        }
        if hot
            && self
                .blocks
                .get(&target)
                .is_some_and(|b| b.canon && (self.tc_tierup || !b.cached))
            && !self.tierup_failed.contains(&target)
            && !self.t2_in_flight(target)
        {
            if self.tierup_failed.len() < unitrt::TIERUP_FAILED_MAX {
                // (the drop moved the epoch: this slot is linked at its next exit)
                return self.tier_up(target, gpr);
            }
            unitrt::TIERUP_CAPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // A translated target needs no page check: its page was verified when it was translated,
        // and a protection change, free or unmap there drops the translation. Only a target to
        // translate asks the (lossy) set of verified pages: with the set alone, the targets of a
        // large image's code evicted each other there, every exit through an unlinked slot came
        // back for the lock, and a renderer's threads waited on it (x86-emulator.md 10.33).
        let known = self.blocks.get(&target).map(|b| b.host);
        if known.is_none() && !exec::verified(target) {
            return;
        }
        // Config::prelock: an untranslated target with atomic-adjacent neighbours is left to
        // the next dispatch (`lookup_prelock`) so its neighbours are translated first.
        if known.is_none()
            && self.cfg.prelock
            && tc::mode() != tc::Mode::Verify
            && !self.prelock_wants(target).is_empty()
        {
            return;
        }
        // the translation's push and the slot patches below under one W^X toggle pair
        let _w = cache::WriteWindow::open();
        let th = match known {
            Some(h) => Some(h),
            // (a cached block, all checks under the lock, if its image's file is in memory)
            None if self.tc_load
                && !hot
                && let Some(h) = self.tc_try(target, None) =>
            {
                Some(h)
            }
            None if !hot && let Some(h) = self.stage_take(target) => Some(h),
            None => {
                self.unit_now = hot && self.unit_hot;
                // SAFETY: slot is a 4-byte instruction inside our cache.
                self.t2f_call = a64::is_bl(unsafe { *(slot as *const u32) });
                let h = self.compile_pred(target, gpr).ok();
                self.unit_now = false;
                self.t2f_call = false;
                if hot && self.unit_hot && h.is_some() {
                    unitrt::HOT_TIERUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                self.need_verify = None;
                h
            }
        };
        if heat_hold_new {
            if self.unit_heat_map.len() >= UNIT_HEAT_MAX
                && !self.unit_heat_map.contains_key(&target)
            {
                self.unit_heat_map.clear();
            }
            let h = self.unit_heat_map.entry(target).or_insert(0);
            *h = h.saturating_add(1);
            unitrt::UNIT_HEAT_WAITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        // A cache replacement or invalidation during compile() (or since): don't patch.
        if let Some(th) = th
            && epoch == self.epoch
        {
            self.patch_slot(slot, target, th);
        }
    }

    /// Where a link from the slot at `slot` enters `target`'s translation at `th`: past its
    /// safe-point check (`ldrb w16, [x28, #PENDING]; cbnz w16`) when the target's guest address
    /// is above the start of the block holding the slot (x86-emulator.md 10.38). Every loop
    /// still passes a check: a block entered infinitely often whose start is the lowest of
    /// those is entered by a link from a block starting at or above it (checked), or from the
    /// dispatcher (the table's entries are the checked ones); a return lands in a block
    /// entered before. `Config::back_edge_checks` off: always the check.
    fn link_entry(&self, slot: usize, target: u64, th: usize, is_bl: bool) -> usize {
        if !self.cfg.back_edge_checks {
            return th;
        }
        let Some((_, &src)) = self.by_host.range(..=slot).next_back() else {
            return th;
        };
        let skip_leaf = self.cfg.leaf_poll
            && is_bl
            && self.blocks.get(&target).is_some_and(|b| b.pure_ret_leaf);
        if target <= src && !skip_leaf {
            return th;
        }
        // SAFETY: the target's first two words, inside our cache (a block has at least two).
        let (w0, w1) = unsafe { (*(th as *const u32), *((th + 4) as *const u32)) };
        if w0 == safe_point_word() && w1 & 0xff00_001f == 0x3500_0010 {
            th + 8
        } else {
            th
        }
    }

    /// Patch the exit slot at `slot` into a direct branch to `target`'s translation at `th`
    /// (both current: the caller checked), registered in the target's `incoming`. False when
    /// it was linked there already.
    fn patch_slot(&mut self, slot: usize, target: u64, th: usize) -> bool {
        // SAFETY: slot is a 4-byte instruction inside our cache.
        let old = unsafe { *(slot as *const u32) };
        let th = self.link_entry(slot, target, th, a64::is_bl(old));
        {
            // (beyond reach, Config::cache_units: through a veneer in the slot's unit)
            let Some(to) = self.link_to(slot, th) else {
                return false;
            };
            let w = if a64::is_bl(old) {
                a64::bl_word(slot, to)
            } else {
                a64::b_word(slot, to)
            };
            if old == w {
                // linked already (two threads left through it before either linked it, or
                // a pre-link): a second `incoming` entry would restore the link, not the
                // exit, when the target is dropped
                return false;
            }
            self.cache.write(slot, &[w]);
            if let Some(b) = self.blocks.get_mut(&target) {
                b.incoming.push((slot, old));
            }
            // A conditional exit (`b.cc taken; <fallthrough>; taken: B target`): the B.cond
            // goes straight to the target when it reaches, one taken branch instead of two.
            // Undone with the slot when the target is dropped. Under `Config::bcond_exact`,
            // use the exact B.cond offset recorded when the slot was emitted (so multi-word
            // fall-throughs still retarget); when off, keep the legacy `slot - 8` check.
            if !a64::is_bl(old) {
                let at = if self.cfg.bcond_exact {
                    self.by_host
                        .range(..=slot)
                        .next_back()
                        .and_then(|(&src_host, &src)| {
                            let b = self.blocks.get(&src)?;
                            let off = (slot - src_host) as u32;
                            b.bcond_slots
                                .iter()
                                .find(|&&(s, _)| s == off)
                                .map(|&(_, bc)| src_host + bc as usize)
                        })
                } else {
                    Some(slot - 8)
                };
                if let Some(at) = at {
                    // SAFETY: a 4-byte instruction of the same block inside our cache (with
                    // `bcond_exact` off, the safe-point check comes first so `slot - 8` is inside
                    // the block; with `bcond_exact` on, `bc` was recorded from this block).
                    let bw = unsafe { *(at as *const u32) };
                    if let Some(nw) = a64::bcond_retarget(bw, at, slot, to) {
                        self.cache.write(at, &[nw]);
                        if let Some(b) = self.blocks.get_mut(&target) {
                            b.incoming.push((at, bw));
                        }
                    }
                }
            }
            self.stats.links += 1;
            if self.cfg.x87_zone_links {
                self.zone_express(slot, target);
            }
        }
        true
    }

    /// `Config::x87_zone_links`: the slot at `slot` was linked to `target`; when it is an
    /// exit left in an x87 zone and the target's first instruction opens one, its express word
    /// (and the B.cond to it) branch to the target's code past that zone switch: straight
    /// there for a forward link (as `link_entry`), through the stub that keeps the safe-point
    /// check otherwise. Undone with the slot when the target is dropped (`incoming`).
    fn zone_express(&mut self, slot: usize, target: u64) {
        let Some((&src_host, &src)) = self.by_host.range(..=slot).next_back() else {
            return;
        };
        let Some(&(xs, _, bc)) = self.blocks.get(&src).and_then(|b| {
            let z = b.zone.as_ref()?;
            z.express.iter().find(|e| src_host + e.1 as usize == slot)
        }) else {
            return;
        };
        let Some(b) = self.blocks.get(&target) else {
            return;
        };
        let Some((fwd, chk)) = b.zone.as_ref().and_then(|z| z.entry) else {
            return;
        };
        let to = b.host
            + if self.cfg.back_edge_checks && target > src {
                fwd
            } else {
                chk
            } as usize;
        let xs = src_host + xs as usize;
        // SAFETY: the express word, a 4-byte instruction of the linking block in our cache.
        let old = unsafe { *(xs as *const u32) };
        if old != a64::NOP || !a64::b_reaches(xs, to) {
            return;
        }
        self.cache.write(xs, &[a64::b_word(xs, to)]);
        ZONE_EXPRESS_LINKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut undo = vec![(xs, old)];
        if let Some(bc) = bc {
            let at = src_host + bc as usize;
            // SAFETY: as above (the B.cond before the exit).
            let bw = unsafe { *(at as *const u32) };
            if let Some(nw) = a64::bcond_retarget(bw, at, xs, to) {
                self.cache.write(at, &[nw]);
                undo.push((at, bw));
            }
        }
        if let Some(b) = self.blocks.get_mut(&target) {
            b.incoming.extend(undo);
        }
    }

    /// Flags (6-bit mask) live on entry to `addr`, by peeking at the code there.
    pub(crate) fn live_in(&mut self, addr: u64, depth: u32) -> u64 {
        #[cfg(test)]
        {
            self.live_in_calls += 1;
        }
        if self.smc_retries > 0 {
            // translated again because code it read changed under it (`publish`): no
            // look-ahead, so nothing outside its own bytes can change under this one, and the
            // retry cannot repeat for the same reason
            return crate::state::fl::ARITH;
        }
        let dry = self.track_reads;
        // (keyed by depth too: a shallower look-ahead is more conservative, and a memo of one
        // reused at another depth made the result depend on the order of translations; and by
        // the switches the look-ahead reads, which statemap_check's arms change under the
        // Jit's memos: a memo computed without fault_flags read as none live on an internal
        // back edge whose block entry, with them, reads every flag)
        let c = &self.cfg;
        let switches = c.fault_flags as u64
            | (c.x64_flags_calls as u64) << 1
            | (c.flags_through_calls as u64) << 2
            | (c.fp_exceptions as u64) << 3;
        let key = addr << 7 | switches << 2 | depth.min(3) as u64;
        if let Some(&m) = self.live_memo.get(&key) {
            match self.ahead_memo.get(&key) {
                Some(r) => self.ahead.extend_from_slice(r),
                None => self.ahead.push((addr, addr + 1)),
            }
            if dry {
                // the reads the memo was computed from count as this translation's
                match self.dry_memo.get(&key) {
                    Some((r, b)) => {
                        self.dry_reads.extend_from_slice(r);
                        self.dry_bytes.extend_from_slice(b);
                    }
                    None => self.dry_bad = true,
                }
            }
            return m;
        }
        let (k, kb, ka) = (self.dry_reads.len(), self.dry_bytes.len(), self.ahead.len());
        // (an empty run of its own: what it decodes from addr on grows it, never a run of an
        // earlier memo that happens to end at addr)
        self.ahead.push((addr, addr));
        let m = self.live_in_uncached(addr, depth);
        self.live_memo.insert(key, m);
        self.ahead_memo.insert(key, self.ahead[ka..].into());
        if dry {
            let r = self.dry_reads[k..].to_vec();
            let b = self.dry_bytes[kb..].to_vec();
            self.dry_memo.insert(key, (r, b));
        }
        m
    }

    fn live_in_uncached(&mut self, mut addr: u64, depth: u32) -> u64 {
        #[cfg(test)]
        {
            self.live_in_misses += 1;
        }
        use crate::state::fl::ARITH;
        let mut live = 0;
        let mut written = 0;
        let mut win = xcopy::Window::default();
        let mut page = u64::MAX;
        for _ in 0..48 {
            // (a probe logs RFLAGS: VMMATE_X86_PROBE)
            if self.is_exit(addr) || probe::at(addr) {
                return live | (ARITH & !written);
            }
            // Translators stop before a native-bound address; its native code may fault.
            if self.cfg.fault_flags && self.native_at(addr).is_some() {
                self.memo_lo = self.memo_lo.min(addr);
                self.memo_hi = self.memo_hi.max(addr.saturating_add(1));
                return live | (ARITH & !written);
            }
            // a successor may be unmapped (code may jump to an address it wants to fault
            // on: one such read here made a host fault that hung the thread), or the
            // code may end right before an unreadable page: peek only at readable bytes
            let n = code_avail(addr);
            if n == 0 {
                return live | (ARITH & !written);
            }
            // The bytes it decodes must not change unseen: each page gets its smc
            // slot before it is read, as the block's own pages get theirs at publish, with this
            // translator among its owners (a write, or a protection change that grants write
            // access, then drops what read it, Block::ahead, and the filters in front of
            // invalidate see the slot); a page given up, or one left writable with no slot, has
            // its flags taken as live. Both pages an instruction may span, once per page.
            let ps = smc::page_size();
            for a in [addr, addr + n as u64 - 1] {
                if a & !(ps - 1) == page {
                    continue;
                }
                page = a & !(ps - 1);
                if smc::given_up(a) {
                    return live | (ARITH & !written);
                }
                if let Some(me) = self.smc_id
                    && !smc::owned(me, a)
                {
                    smc::protect(me, &mut self.alias, a, a + 1);
                    AHEAD_PROTECTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // (nothing copied before the protection is decoded)
                    win = xcopy::Window::default();
                }
                if smc::untracked_writable(a) {
                    return live | (ARITH & !written);
                }
            }
            // a copy (xcopy): one that faults (unmapped meanwhile) ends the look-ahead
            let Some(bytes) = win.bytes(addr, n) else {
                return live | (ARITH & !written);
            };
            let Ok(i) = decode::decode_mode(bytes, addr, self.cfg.bits32) else {
                return live | (ARITH & !written);
            };
            self.memo_lo = self.memo_lo.min(addr);
            self.memo_hi = self.memo_hi.max(addr + i.len as u64);
            let end = addr + i.len as u64;
            match self.ahead.last_mut() {
                Some(r) if r.1 == addr => r.1 = end,
                _ => self.ahead.push((addr, end)),
            }
            if self.track_reads {
                self.dry_reads.push((addr, i.len as u32));
                self.dry_bytes.extend_from_slice(&bytes[..i.len as usize]);
            }
            let (r, w) = translate::flag_rw_faults(&i, &self.cfg);
            live |= r & !written;
            written |= w;
            if written & ARITH == ARITH {
                return live;
            }
            let next = addr + i.len as u64;
            match i.op {
                decode::Op::Jcc
                | decode::Op::Loop
                | decode::Op::Loope
                | decode::Op::Loopne
                | decode::Op::Jrcxz => {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    let a = self.live_in(i.target, depth - 1);
                    let b = self.live_in(next, depth - 1);
                    return live | ((a | b) & !written);
                }
                decode::Op::Jmp => {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    return live | (self.live_in(i.target, depth - 1) & !written);
                }
                decode::Op::Call
                    if (self.cfg.bits32 || self.cfg.x64_flags_calls)
                        && self.cfg.flags_through_calls =>
                {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    return live | (self.live_in(i.target, depth - 1) & !written);
                }
                // Windows x64 ABI rule (VMMATE_X86_X64_FLAGS_CALLS=0): flags are not preserved
                // across calls and returns (32-bit code, and x64 code by default, may pass results
                // in flags: see translate's block liveness), but for `call $+5`, whose "callee" is
                // the code after it.
                decode::Op::Call | decode::Op::CallInd | decode::Op::Ret
                    if !self.cfg.bits32
                        && !self.cfg.x64_flags_calls
                        && !(i.op == decode::Op::Call && i.target == next) =>
                {
                    return live;
                }
                _ if i.is_block_end() => return live | (ARITH & !written),
                _ => {}
            }
            addr = next;
        }
        live | (ARITH & !written)
    }

    /// Read-only static flag liveness at `addr` for run-time exit cleanup (`FP_STEP`, `SMC_STEP`,
    /// `SMC_STALE`, `SAFE_POINT` on SMC-retried blocks). Unlike [`Self::live_in`], this
    /// never mutates SMC/memo state and does not bail on given-up pages or `smc_retries > 0`,
    /// because the answer is used once right now rather than baked into a translation.
    pub(crate) fn live_in_readonly(&self, mut addr: u64, depth: u32) -> u64 {
        use crate::state::fl::ARITH;
        let mut live = 0;
        let mut written = 0;
        let mut win = xcopy::Window::default();
        for _ in 0..256 {
            if self.is_exit(addr)
                || probe::at(addr)
                || (self.cfg.fault_flags && self.native_at(addr).is_some())
            {
                return live | (ARITH & !written);
            }
            let n = code_avail(addr);
            if n == 0 {
                return live | (ARITH & !written);
            }
            let Some(bytes) = win.bytes(addr, n) else {
                return live | (ARITH & !written);
            };
            let Ok(i) = decode::decode_mode(bytes, addr, self.cfg.bits32) else {
                return live | (ARITH & !written);
            };
            let (r, w) = translate::flag_rw_faults(&i, &self.cfg);
            live |= r & !written;
            written |= w;
            if written & ARITH == ARITH {
                return live;
            }
            let next = addr + i.len as u64;
            match i.op {
                decode::Op::Jcc
                | decode::Op::Loop
                | decode::Op::Loope
                | decode::Op::Loopne
                | decode::Op::Jrcxz => {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    let a = self.live_in_readonly(i.target, depth - 1);
                    let b = self.live_in_readonly(next, depth - 1);
                    return live | ((a | b) & !written);
                }
                decode::Op::Jmp => {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    return live | (self.live_in_readonly(i.target, depth - 1) & !written);
                }
                decode::Op::Call
                    if (self.cfg.bits32 || self.cfg.x64_flags_calls)
                        && self.cfg.flags_through_calls =>
                {
                    if depth == 0 {
                        return live | (ARITH & !written);
                    }
                    return live | (self.live_in_readonly(i.target, depth - 1) & !written);
                }
                decode::Op::Call | decode::Op::CallInd | decode::Op::Ret
                    if !self.cfg.bits32
                        && !self.cfg.x64_flags_calls
                        && !(i.op == decode::Op::Call && i.target == next) =>
                {
                    return live;
                }
                _ if i.is_block_end() => return live | (ARITH & !written),
                _ => {}
            }
            addr = next;
        }
        live | (ARITH & !written)
    }

    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn test_live_in(&mut self, addr: u64, depth: u32) -> u64 {
        self.live_in(addr, depth)
    }

    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn test_live_in_readonly(&self, addr: u64, depth: u32) -> u64 {
        self.live_in_readonly(addr, depth)
    }

    /// True when host `pc` lies inside the `byte_check` prologue of a dead-entry block
    /// ([`Block::dead_check_end`], async-signal-safe).
    pub(crate) fn in_dead_check(&self, pc: usize) -> bool {
        if let Some(b) = self
            .by_host
            .range(..=pc)
            .next_back()
            .and_then(|(_, &rip)| self.blocks.get(&rip))
            .filter(|b| pc >= b.host && pc < b.host + b.host_len)
        {
            return b.dead_check_end != 0 && pc < b.host + b.dead_check_end as usize;
        }
        for dead in std::iter::once(&self.dead).chain(self.retired.iter().rev().map(|r| &r.dead)) {
            let Some((&host, &(len, _, _, check_end))) = dead.range(..=pc).next_back() else {
                continue;
            };
            if pc >= host && pc < host + len {
                return check_end != 0 && pc < host + check_end as usize;
            }
        }
        false
    }
}

/// [lo, hi) runs sorted, with overlapping and touching ones merged (a block's look-ahead often
/// reads the same callee more than once: through memo hits and several exits).
/// Merged in `v` (its room kept), returned as the block's own exact copy.
fn merge_runs(v: &mut Vec<(u64, u64)>) -> Box<[(u64, u64)]> {
    v.sort_unstable();
    v.dedup_by(|cur, prev| {
        let joins = cur.0 <= prev.1;
        if joins {
            prev.1 = prev.1.max(cur.1);
        }
        joins
    });
    v[..].into()
}

/// Can the decoder read guest code at `addr` (up to the longest instruction)? Probes with
/// `mach_vm_read_overwrite`, which reports instead of faulting.
/// How many bytes of guest code at `addr` the decoder may read: [`decode::MAX_LEN`], or fewer
/// when the code ends right before an unreadable page (JIT code at the end of its region:
/// SpiderMonkey put instructions at page offset 0xff3 with nothing mapped after them, and the
/// emulator, which needed 15 readable bytes, raised an execute fault there), 0 when
/// `addr` itself is unreadable.
pub fn code_avail(addr: u64) -> usize {
    if code_readable(addr) {
        return decode::MAX_LEN;
    }
    let to_end = (0x1000 - (addr & 0xfff)) as usize;
    if to_end < decode::MAX_LEN && byte_readable(addr) {
        to_end
    } else {
        0
    }
}

#[cfg(not(target_os = "macos"))]
fn byte_readable(addr: u64) -> bool {
    host::maps::readable(addr)
}

#[cfg(target_os = "macos")]
fn byte_readable(addr: u64) -> bool {
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_read_overwrite(t: u32, a: u64, n: u64, d: u64, out: *mut u64) -> i32;
    }
    let mut b = 0u8;
    let mut got = 0u64;
    // SAFETY: the kernel copies into our byte or fails.
    unsafe {
        mach_vm_read_overwrite(mach_task_self_, addr, 1, &mut b as *mut u8 as u64, &mut got) == 0
    }
}

/// Code pages known to be readable (each translation used to probe its pages with
/// `mach_vm_read_overwrite`, up to four Mach calls per block: SQLite's 13.4k translations took
/// 100 ms, 25 ms with this). Forgotten with the translations of their range: protection changes,
/// frees and unmaps notify the emulator.
static READABLE: exec::PageSet = exec::PageSet::new();

/// A copy of guest code at `[addr, addr+len)` faulted: the pages are not known readable any
/// more ([`xcopy::copy`]).
pub(crate) fn forget_readable(addr: u64, len: u64) {
    READABLE.forget(addr, len.max(1));
}

pub fn code_readable(addr: u64) -> bool {
    let end = addr + decode::MAX_LEN as u64 - 1;
    if READABLE.contains(addr >> 12) && READABLE.contains(end >> 12) {
        return true;
    }
    if probe_readable(addr) {
        READABLE.insert(addr >> 12);
        READABLE.insert(end >> 12);
        return true;
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn probe_readable(addr: u64) -> bool {
    let end = addr + decode::MAX_LEN as u64 - 1;
    host::maps::readable(addr) && ((end ^ addr) >> 12 == 0 || host::maps::readable(end))
}

#[cfg(target_os = "macos")]
fn probe_readable(addr: u64) -> bool {
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_read_overwrite(t: u32, a: u64, n: u64, d: u64, out: *mut u64) -> i32;
    }
    let mut buf = [0u8; decode::MAX_LEN];
    let mut got = 0u64;
    // SAFETY: the kernel copies into our buffer or fails; nothing is dereferenced here.
    let kr = unsafe {
        mach_vm_read_overwrite(mach_task_self_, addr, 1, buf.as_mut_ptr() as u64, &mut got)
    };
    let end = addr + decode::MAX_LEN as u64 - 1;
    let kr2 = if (end ^ addr) >> 12 != 0 {
        // SAFETY: as above.
        unsafe {
            mach_vm_read_overwrite(mach_task_self_, end, 1, buf.as_mut_ptr() as u64, &mut got)
        }
    } else {
        0
    };
    kr == 0 && kr2 == 0
}

impl Drop for Jit {
    fn drop(&mut self) {
        let accounted = std::mem::take(&mut self.ic_deopt_slots_accounted);
        if accounted != 0 {
            IC_CALLINL_DEOPT_SLOTS_USED
                .fetch_sub(u64::from(accounted), std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: unmapping our own data area.
        unsafe { libc::munmap(self.data as *mut libc::c_void, data::SIZE) };
    }
}

// ---- shared stubs ----

/// Frame of the enter trampoline: x19..x30 and d8..d15, then the save area of deferred NaN
/// checks ([`FRAME_SAVE`]), the x87 runs' area ([`FRAME_X87`]), the per-thread `IC_DEOPT`
/// miss-bitmap pointer ([`FRAME_IC_MISS`]), and the `Config::vra` NaN-fixup scratch area
/// ([`FRAME_NAN`]).
const FRAME: u32 = FRAME_NAN + 80;

/// Offset from sp (the enter frame: generated code runs on it between calls) of the save area
/// of deferred runs of float operations (x86-emulator.md 10.38, translate/defer.rs): XMMn's
/// value at `FRAME_SAVE + 16 n`, YMMn's upper half at `FRAME_SAVE + 256 + 16 n`.
pub(crate) const FRAME_SAVE: u32 = 160;

/// Offset from sp of the x87 runs' area (112 bytes): a screened run's snapshot
/// (translate/x87run.rs, +0..+88) and a double run's entry FPSR (translate/x87f64.rs, +96).
/// Apart from [`FRAME_SAVE`]'s area, so a run holding SSE instructions can defer their NaN
/// checks.
pub(crate) const FRAME_X87: u32 = FRAME_SAVE + 512;

/// Offset from sp of the per-thread 4096-bit `IC_DEOPT` miss-bitmap pointer (`JitThread::ic_miss`,
/// 8 bytes, passed in `x4` to `enter`). Reserved unconditionally in `enter` (adding
/// one `str x4` and 16 bytes to `FRAME` even when `ic_callinl_deopt == 0`; translated block code
/// stays byte-identical when `ic_callinl_deopt == 0`).
pub(crate) const FRAME_IC_MISS: u32 = FRAME_X87 + 112;

/// Offset from sp of the `Config::vra` out-of-line NaN fixup scratch save area (80 bytes:
/// 5 × 16-byte NEON registers saved/restored by self-contained `nan_fixup`/`nan_fixup2` stubs).
pub(crate) const FRAME_NAN: u32 = FRAME_IC_MISS + 16;
const _: () = assert!(
    FRAME.is_multiple_of(16)
        && FRAME_IC_MISS.is_multiple_of(16)
        && FRAME_NAN.is_multiple_of(16)
        && FRAME_NAN + 64 <= 1008
        && FRAME <= 4095
);

fn spill_all(a: &mut Asm) {
    for k in (0..16).step_by(2) {
        a.stp(GP[k], GP[k + 1], ST, (off::GPR + 8 * k as u32) as i32);
    }
    a.stp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.stp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    for k in (0..16).step_by(2) {
        a.stp_q(k, k + 1, ST, (off::XMM + 16 * k) as i32);
    }
}

fn reload_all(a: &mut Asm) {
    for k in (0..16).step_by(2) {
        a.ldp(GP[k], GP[k + 1], ST, (off::GPR + 8 * k as u32) as i32);
    }
    a.ldp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.ldp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    for k in (0..16).step_by(2) {
        a.ldp_q(k, k + 1, ST, (off::XMM + 16 * k) as i32);
    }
}

/// MXCSR's sticky exception flags live in the host FPSR while generated code runs: the
/// native SSE translations set them as the x86 instructions would (IOC = IE, DZC = ZE,
/// OFC = OE, UFC = UE, IXC = PE), and ARM64EC code called inline reads and writes the same
/// register (`_clearfp`, `fesetexceptflag`: Windows' ARM64EC MXCSR is FPCR/FPSR). FPSR is
/// loaded from `CpuState::mxcsr` on entry and after every helper that may change MXCSR
/// (`helper_fp`: the interpreter's explicit flags, LDMXCSR/FXRSTOR), and stored back
/// (replacing IE/ZE/OE/UE/PE, so a native clear is kept) when generated code is left and
/// before those helpers. DE has no FPSR flag and lives in `mxcsr` alone. Writing FPSR costs
/// ~30 cycles on Apple cores, so it is written only when it differs.
/// Load: FPSR's flags = mxcsr's (x9-x11 clobbered).
fn fpsr_from_mxcsr(a: &mut Asm) {
    a.ldr_uoff(4, 9, ST, off::MXCSR);
    a.and_imm(false, 10, 9, 1);
    a.lsr_imm(false, 9, 9, 1);
    a.and_imm(false, 9, 9, 0x1e);
    a.orr(false, 9, 9, 10);
    a.mrs_fpsr(10);
    a.and_imm(false, 11, 10, 0x1f);
    a.cmp(false, 11, 9);
    let same = a.bcond_fwd(Cond::Eq);
    a.and_imm(false, 10, 10, 0xffff_ffe0);
    a.orr(false, 10, 10, 9);
    a.msr_fpsr(10);
    let here = a.pos();
    a.fix_bcond(same, here);
}

/// [`fpsr_to_mxcsr`]'s PE for a flush: `fpsr` = FPSR, `mx` = mxcsr (clobbered).
pub(crate) fn ue_pe(a: &mut Asm, fpsr: R, mx: R) {
    let fz = a.tbz_fwd(true, mx, 15);
    let no_fz = a.tbz_fwd(false, mx, 6);
    let here = a.pos();
    a.fix_tbz(fz, here);
    a.lsr_imm(false, mx, mx, 1);
    a.bic(false, mx, fpsr, mx);
    a.and_imm(false, mx, mx, 8);
    a.orr_lsl(false, fpsr, fpsr, mx, 1);
    let here = a.pos();
    a.fix_tbz(no_fz, here);
}

/// Store: mxcsr's IE/ZE/OE/UE/PE = FPSR's (DE and the control bits kept; x9-x11 clobbered).
/// Under FPCR.FZ (MXCSR.FTZ or DAZ: [`fpcr_stub`]) a flushed result raises UFC alone where x86
/// raises UE and PE (SDM vol. 1 10.2.3.3): a UFC raised since FPSR was loaded (mxcsr's UE
/// clear) also gives PE then (a UE set by LDMXCSR stays without PE). MXCSR's FTZ/DAZ decide,
/// not FPCR (the default inside a translated x87 run).
fn fpsr_to_mxcsr(a: &mut Asm) {
    a.mrs_fpsr(9);
    a.ldr_uoff(4, 10, ST, off::MXCSR);
    ue_pe(a, 9, 10);
    a.and_imm(false, 10, 9, 1);
    a.and_imm(false, 9, 9, 0x1e);
    a.orr_lsl(false, 9, 10, 9, 1);
    a.ldr_uoff(4, 10, ST, off::MXCSR);
    assert!(a.and_imm(false, 11, 10, 0xffff_ffc0));
    a.and_imm(false, 10, 10, 2);
    a.orr(false, 10, 10, 11);
    a.orr(false, 10, 10, 9);
    a.str_uoff(4, 10, ST, off::MXCSR);
}

/// Test hook [`MUTATE`] only: give the host registers that generated code finds holding values
/// of Rust code (entering from the run loop, back from a helper) fixed values: `gprs`, v16-v31
/// and NZCV. Unbroken translations write these before reading them; a mutant that drops such
/// a write would otherwise read what the Rust code left (stack and heap addresses, which move
/// with ASLR, and values that differ between debug and release builds), and be caught or
/// survive depending on the run and the build (tests/mutation.rs, 2026-10-19).
fn scrub_for_mutants(a: &mut Asm, gprs: &[R]) {
    for &r in gprs {
        a.mov(true, r, 31);
    }
    for v in 16..32 {
        a.movi_16b(v, 0);
    }
    a.msr_nzcv(31);
}

/// MXCSR's controls in FPCR while generated code runs (x86-emulator.md 10.15): RMode for RC
/// (its two bits swapped: x86 1 = down, 2 = up; ARM 1 = up, 2 = down; as Wine's
/// `mxcsr_to_fpcsr`), FZ for FTZ or DAZ, never the guest's trap enables (masked exceptions
/// only). ARM's FZ flushes inputs and outputs together: exact for FTZ|DAZ, the usual case.
/// FTZ alone adds FPCR.IDE: an operation with a denormal input (which FZ would flush and x86
/// keeps) traps instead (fault.rs `try_fp_trap`) and the run loop re-runs its instruction in the
/// interpreter ([`FP_STEP`]); denormal inputs are rare under FTZ, which keeps results from
/// becoming denormal. DAZ alone (FZ's flushed outputs would be denormals there, and no trap
/// reports a flushed output) runs in the interpreter altogether ([`Jit::run`]); FZ here only
/// covers the instructions before generated code leaves. The host default (0: nearest, no
/// flushing, no traps) holds whenever Rust code runs: the stubs below switch around the run
/// loop and the helpers, and translated x87 code, which computes as the interpreter only under
/// the default, switches around its runs (translate.rs `x87_zone`); the ncall stubs clear
/// only IDE around T1 native functions (which run under MXCSR's RMode/FZ, as on x86). Inline ARM64EC calls (`ec_call`, x86-emulator.md 10.15 item 3)
/// and signal or APC handlers that interrupt generated code inherit the guest's FPCR (RMode,
/// FZ, and IDE under FTZ alone: fault.rs `try_fp_trap` claims such a trap outside generated
/// code while IDE is the only enable and clears IDE in that context). w16 = MXCSR; FPCR is
/// written only when it differs (an MSR costs more than the MRS); x16/x17 clobbered; RET to x30.
/// FPCR.AH (and FIZ, NEP) stay 0: `Config::x87_neon_zone`'s certified x87 passes run under this
/// FPCR, and their guard's FMAX keeps a NaN only with AH = 0 (an AFP path that sets AH must turn
/// that switch off or extend its entry check, translate/x87f64.rs `Tr::x87_f64_zone_check`).
/// `track` (`Config::native_fpcr`): FZ16 is set too where MXCSR has DAZ (beside FZ: the "FTZ
/// or DAZ" entries). `word` (the resume stub's fold is built: `Config::native_fpcr` or
/// `Config::fp_exceptions`, x64 with `inline_ec`): the FPCR it decided on is also kept in the
/// state ([`crate::state::PENDING_FPCR`]), for the compare at an inline native call's return.
/// `hw` ([`Stubs::hw`], `Config::fp_exceptions` on): IOE, DZE and OFE among them are set too
/// where MXCSR unmasks invalid, zero-divide and overflow (the hardware path, fpx::Mode::Hw: a
/// trap leaves generated code for the interpreter, fault.rs `try_fp_trap`); MXCSR for them is
/// read from the state, which every caller stored w16 to.
/// `afp` ([`Config::afp`], FEAT_AFP): FPCR = RMode | FZ for FTZ | FIZ for DAZ | AH | NEP, with no
/// trap for FTZ alone (FZ then flushes outputs only, FIZ inputs only: both exact), and the
/// word gets bit 17 for AH (the resume stub's compare then sees a callee that cleared it).
fn fpcr_stub(a: &mut Asm, track: bool, word: bool, hw: u32, afp: bool, mode: FpMode) {
    let arm = |a: &mut Asm| {
        if hw == 0 {
            return;
        }
        // x17 bits 7, 9, 10 = IM, ZM, OM inverted: 1 = unmasked
        a.ldr_uoff(4, 17, ST, off::MXCSR);
        assert!(a.eor_imm(false, 17, 17, 0x780));
        let mut at = 0;
        let ioe = hw & crate::fpx::FPCR_IOE != 0;
        let (dze, ofe) = (
            hw & crate::fpx::FPCR_DZE != 0,
            hw & crate::fpx::FPCR_OFE != 0,
        );
        if ioe {
            a.lsr_imm(false, 17, 17, 7);
            at = 7;
            a.bfi(true, 16, 17, 8, 1);
        }
        match (dze, ofe) {
            (true, true) => {
                a.lsr_imm(false, 17, 17, 9 - at);
                a.bfi(true, 16, 17, 9, 2);
            }
            (true, false) => {
                a.lsr_imm(false, 17, 17, 9 - at);
                a.bfi(true, 16, 17, 9, 1);
            }
            (false, true) => {
                a.lsr_imm(false, 17, 17, 10 - at);
                a.bfi(true, 16, 17, 10, 1);
            }
            (false, false) => {}
        }
    };
    if afp && mode == FpMode::Plain {
        debug_assert!(!track, "Config::afp is never set with native_fpcr");
        // x17 = FIZ (DAZ, bit 0) | AH | NEP; w16 >> 13: RC in bits 0..1 (x86 1 = down, ARM
        // RMode 2; x86 2 = up, RMode 1: swapped), FTZ in bit 2; no flags touched
        a.ubfx(false, 17, 16, 6, 1);
        assert!(a.orr_imm(true, 17, 17, 6));
        a.lsr_imm(false, 16, 16, 13);
        a.bfi(true, 17, 16, 23, 1);
        a.lsr_imm(false, 16, 16, 1);
        a.bfi(true, 17, 16, 22, 1);
        a.lsr_imm(false, 16, 16, 1);
        a.bfi(true, 17, 16, 24, 1);
        a.mov(true, 16, 17);
        arm(a);
        if word {
            a.lsr_imm(true, 17, 16, 8);
            assert!(a.orr_imm(true, 17, 17, 1 << 17));
            a.str_uoff(4, 17, ST, off::PENDING + crate::state::PENDING_FPCR as u32);
        }
        a.mrs_fpcr(17);
        a.eor(true, 17, 17, 16);
        let same = a.cbz_fwd(true, false, 17);
        a.msr_fpcr(16);
        let here = a.pos();
        a.fix_bcond(same, here);
        a.ret();
        return;
    }
    if mode == FpMode::Afpcr {
        // x16 = RMode (RC, its two bits swapped) << 22 | FTZ << 24 (FZ) | DAZ << 19 (FZ16): no
        // trap enable and no table; FZ and FZ16 are don't-cares in compatibility mode and carry
        // FTZ and DAZ to AFPCR below, as Wine's mxcsr_to_fpcsr maps them for native code
        a.ubfx(false, 17, 16, 14, 1);
        let lo = a.tbz_fwd(false, 16, 13);
        assert!(a.orr_imm(false, 17, 17, 2));
        let here = a.pos();
        a.fix_tbz(lo, here);
        a.lsl_imm(true, 17, 17, 22);
        let no_ftz = a.tbz_fwd(false, 16, 15);
        assert!(a.orr_imm(true, 17, 17, 1 << 24));
        let here = a.pos();
        a.fix_tbz(no_ftz, here);
        let no_daz = a.tbz_fwd(false, 16, 6);
        assert!(a.orr_imm(true, 17, 17, 1 << 19));
        let here = a.pos();
        a.fix_tbz(no_daz, here);
        a.mov(true, 16, 17);
    } else {
        // x17 = the index of a 4-bit entry in FPCR_TABLE: RC, + 4 for FTZ or DAZ, + 8 for FTZ
        // alone; where FZ is inert ([`fz_inert`]) + 8 for FTZ with DAZ too: FZ|IDE, whose IDE
        // traps hand a denormal input to the interpreter (exact under any MXCSR), as for FTZ alone
        a.ubfx(false, 17, 16, 13, 2);
        if mode == FpMode::FzInert {
            let no_ftz = a.tbz_fwd(false, 16, 15);
            a.add_imm(false, 17, 17, 8);
            let ftz_done = a.bcond_fwd(Cond::Al);
            let here = a.pos();
            a.fix_tbz(no_ftz, here);
            let no_daz = a.tbz_fwd(false, 16, 6);
            a.add_imm(false, 17, 17, 4);
            let here = a.pos();
            a.fix_tbz(no_daz, here);
            a.fix_bcond(ftz_done, here);
        } else {
            let no_ftz = a.tbz_fwd(false, 16, 15);
            a.add_imm(false, 17, 17, 4);
            let both = a.tbz_fwd(true, 16, 6);
            a.add_imm(false, 17, 17, 4);
            let ftz_done = a.bcond_fwd(Cond::Al);
            let here = a.pos();
            a.fix_tbz(no_ftz, here);
            let no_daz = a.tbz_fwd(false, 16, 6);
            a.add_imm(false, 17, 17, 4);
            let here = a.pos();
            a.fix_tbz(both, here);
            a.fix_tbz(no_daz, here);
            a.fix_bcond(ftz_done, here);
        }
        a.lsl_imm(false, 17, 17, 2);
        a.mov_imm(true, 16, FPCR_TABLE);
        a.lsrv(true, 17, 16, 17);
        // x16 = RMode << 22 | FZ << 24 (entry bits 0..2), | IDE (bit 15) for entry bit 3 unless
        // the thread's traps are throttled (a trap storm: fault.rs `fp_trap_rate`; plain FZ then)
        a.and_imm(false, 16, 17, 7);
        a.lsl_imm(true, 16, 16, 22);
        let no_ide = a.tbz_fwd(false, 17, 3);
        a.ldr_uoff(
            1,
            17,
            ST,
            off::PENDING + crate::state::PENDING_FP_THROTTLE as u32,
        );
        let throttled = a.cbz_fwd(false, true, 17);
        assert!(a.orr_imm(true, 16, 16, 0x8000));
        if track {
            // FZ without IDE (the entry's bit 2 without its bit 3) is "FTZ or DAZ" with DAZ set:
            // FZ16
            let ide_done = a.bcond_fwd(Cond::Al);
            let here = a.pos();
            a.fix_tbz(no_ide, here);
            let no_fz = a.tbz_fwd(false, 17, 2);
            assert!(a.orr_imm(true, 16, 16, 1 << 19));
            let here = a.pos();
            a.fix_tbz(no_fz, here);
            a.fix_bcond(throttled, here);
            a.fix_bcond(ide_done, here);
        } else {
            let here = a.pos();
            a.fix_tbz(no_ide, here);
            a.fix_bcond(throttled, here);
        }
    }
    arm(a);
    if word {
        // the word (x16 holds bits 8..10, 15, 19 and 22..24 only)
        a.lsr_imm(true, 17, 16, 8);
        a.str_uoff(4, 17, ST, off::PENDING + crate::state::PENDING_FPCR as u32);
    }
    // (no flags touched: guest flags may live in NZCV across the LDMXCSR or x87 zone end
    // that calls this)
    a.mrs_fpcr(17);
    a.eor(true, 17, 17, 16);
    let same = a.cbz_fwd(true, false, 17);
    a.msr_fpcr(16);
    let here = a.pos();
    a.fix_bcond(same, here);
    if mode == FpMode::Afpcr {
        afpcr_follow(a, 16, 16, 17);
    }
    a.ret();
}

/// AFPCR = FPCR's FZ (FTZ) << 1 | FZ16 (DAZ) ([`FpMode::Afpcr`]: AFPCR.FTZ and AFPCR.DAZ, x86's
/// two controls, measured exact on M2), written only when it differs: generated code keeps
/// AFPCR this image of FPCR, so every FPCR switch below re-derives it. `src` is read, `t1` (may
/// be `src`) and `t2` are clobbered.
fn afpcr_follow(a: &mut Asm, src: R, t1: R, t2: R) {
    a.ubfx(true, t2, src, 19, 1);
    a.lsr_imm(true, t1, src, 23);
    assert!(a.and_imm(true, t1, t1, 2));
    a.orr_lsl(true, t1, t1, t2, 0);
    a.mrs_afpcr(t2);
    a.eor(true, t2, t2, t1);
    let same = a.cbz_fwd(true, false, t2);
    a.msr_afpcr(t1);
    let here = a.pos();
    a.fix_bcond(same, here);
}

/// AFPCR back to the host default, 0 ([`FpMode::Afpcr`]; `t` clobbered).
fn afpcr_host(a: &mut Asm, t: R) {
    a.mrs_afpcr(t);
    let z = a.cbz_fwd(true, false, t);
    a.msr_afpcr(31);
    let here = a.pos();
    a.fix_bcond(z, here);
}

/// FPCR without its trap enables for a native call, x17 = FPCR (clobbered): IDE (MXCSR.FTZ
/// alone) and, where [`Stubs::hw`] arms them, every enable (bits 8..15), as Windows runs ARM64EC
/// code; FPCR is written only when one was set.
fn ncall_enables_off(a: &mut Asm, hw: u32, afp: bool) {
    if afp {
        // (Config::afp: AH is always set, so FPCR always changes; IDE is never set)
        assert!(a.and_imm(true, 17, 17, !7));
        assert!(a.and_imm(true, 17, 17, !0xff00));
        a.msr_fpcr(17);
        return;
    }
    if hw == 0 {
        let z = a.tbz_fwd(false, 17, 15);
        assert!(a.and_imm(true, 17, 17, !0x8000));
        a.msr_fpcr(17);
        let here = a.pos();
        a.fix_tbz(z, here);
        return;
    }
    assert!(a.and_imm(true, 17, 17, 0xff00));
    let z = a.cbz_fwd(true, false, 17);
    a.mrs_fpcr(17);
    assert!(a.and_imm(true, 17, 17, !0xff00));
    a.msr_fpcr(17);
    let here = a.pos();
    a.fix_bcond(z, here);
}

/// [`fpcr_stub`]'s entries, 4 bits each: RMode | FZ << 2 | IDE << 3, indexed by RC (+ 4: FTZ
/// or DAZ, + 8: FTZ alone).
const FPCR_TABLE: u64 = 0xfdec_7564_3120;

/// The FPCR trap enables (IOE, DZE, OFE, UFE, IXE, IDE): only IDE is ever set ([`fpcr_stub`]).
pub(crate) const FPCR_TRAPS: u64 = 0x9f00;

/// MXCSR with FTZ without DAZ: generated code runs under FPCR.FZ|IDE ([`fpcr_stub`]).
pub(crate) fn mxcsr_ftz_alone(mxcsr: u32) -> bool {
    mxcsr & 0x8040 == 0x8000
}

/// Apple's x86-64 compatibility mode accepts FPCR.FZ but flushes nothing (measured on M2:
/// `vmmate_hostcaps::fz_flushes` on a hardware-TSO thread): set by
/// [`probe_fp_host`] on the thread that decides a process's code generation, before its first
/// [`Jit`]. Generated code then keeps FPCR.IDE beside FZ whenever MXCSR has FTZ, DAZ with it
/// too ([`fpcr_stub`]), so a denormal input traps to the interpreter as under FTZ alone.
static FZ_INERT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether FPCR.FZ is inert for this process's guest threads ([`FZ_INERT`]).
pub fn fz_inert() -> bool {
    FZ_INERT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`FZ_INERT`] (tests; the embedder calls [`probe_fp_host`]).
pub fn set_fz_inert(on: bool) {
    FZ_INERT.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Apple's AFPCR (s3_6_c15_c2_5) carries x86's DAZ and FTZ on this process's guest threads
/// (`vmmate_hostcaps::afpcr_works` where FPCR.FZ is inert: Apple's x86-64 compatibility mode;
/// measured on M2): set by [`probe_fp_host`] with [`Config::afpcr`]. Rust code reads it
/// here (the interpreter's entries, the trap handler); generated code from the config.
static AFPCR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether AFPCR carries MXCSR's DAZ and FTZ ([`AFPCR`]).
pub fn afpcr() -> bool {
    AFPCR.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`AFPCR`] (the embedder through [`probe_fp_host`]; tests).
pub fn set_afpcr(on: bool) {
    AFPCR.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Probe the calling thread, in the mode guest threads run in: whether FPCR.FZ is inert
/// (`vmmate_hostcaps::fz_flushes`) and, if so, whether AFPCR serves instead
/// (`vmmate_hostcaps::afpcr_works`, its SIGILL caught where absent). Sets [`FZ_INERT`] and
/// [`AFPCR`] and returns both; the caller sets [`Config::afpcr`] from the second. Inert without
/// AFPCR keeps the trap path of [`fpcr_stub`]'s [`FpMode::FzInert`].
pub fn probe_fp_host() -> (bool, bool) {
    let inert = !vmmate_hostcaps::fz_flushes();
    let afp = inert && vmmate_hostcaps::afpcr_works();
    set_fz_inert(inert);
    set_afpcr(afp);
    (inert, afp)
}

/// How [`fpcr_stub`] maps MXCSR's controls for a process ([`FpMode::of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FpMode {
    /// FPCR.FZ for FTZ or DAZ, IDE for FTZ alone, DAZ alone in the interpreter.
    Plain,
    /// FZ inert, no AFPCR: FZ|IDE for any FTZ ([`fz_inert`]).
    FzInert,
    /// AFPCR.DAZ and AFPCR.FTZ, exact for every MXCSR; FPCR carries RMode, FTZ in FZ and DAZ in
    /// FZ16 (don't-cares there) ([`Config::afpcr`]).
    Afpcr,
}

impl FpMode {
    fn of(cfg: &Config) -> Self {
        if cfg.afpcr {
            Self::Afpcr
        } else if fz_inert() {
            Self::FzInert
        } else {
            Self::Plain
        }
    }
}

/// Whether the host has FEAT_AFP (FPCR.FIZ and AH; `vmmate_hostcaps`), for the process config
/// line.
pub fn host_afp() -> bool {
    vmmate_hostcaps::host().features.afp
}

/// MXCSR under which generated code runs with FPCR.IDE ([`fpcr_stub`]): FTZ alone, and FTZ
/// with DAZ where FZ is inert ([`fz_inert`]).
pub(crate) fn mxcsr_ide_armed(mxcsr: u32) -> bool {
    !afpcr() && (mxcsr_ftz_alone(mxcsr) || (mxcsr & 0x8000 != 0 && fz_inert()))
}

/// The MXCSR of a thread whose generated code runs in the interpreter ([`fpcr_stub`]): DAZ
/// without FTZ, unless AFPCR expresses it ([`afpcr`]).
pub(crate) fn mxcsr_daz_alone(mxcsr: u32) -> bool {
    mxcsr & 0x8040 == 0x40 && !afpcr()
}

/// FPCR (and AFPCR under [`FpMode::Afpcr`]) back to the host default (x9 clobbered).
fn fpcr_host(a: &mut Asm, mode: FpMode) {
    a.mrs_fpcr(9);
    let z = a.cbz_fwd(true, false, 9);
    a.msr_fpcr(31);
    let here = a.pos();
    a.fix_bcond(z, here);
    if mode == FpMode::Afpcr {
        afpcr_host(a, 9);
    }
}

/// [`Config::ind_probe`]: the shared indirect stub's probe of the hit index for x16 after a table
/// miss (docs/designs/x86-smc-hold.md "2.1 part 2", the race review): the index's first set from
/// HostSlot::HitIndex, its (generation, multiplier) header pair with one LDP (every entry load's
/// address depends on the multiplier, so it is ordered after the generation's load), the set as
/// [`hitindex::HitIndex`]'s hash makes it, the key `x16 EOR generation << 48`, then one LDP per
/// way and a BR to the host of the one whose key matches; no match falls through. A target with
/// any of bits 48-63 set misses first, as HitIndex::key refuses it: the sets keep older
/// generations' keys until the wrap, and `r | (Gs ^ G) << 48` would match one of generation Gs.
/// With that check a match means x16 == r and the entry's generation is G. x16 kept, x9-x11 and x17 clobbered,
/// NZCV untouched (transfer code under NZCV-CARRIER). A hit does not fill the table.
fn hit_index_probe(a: &mut Asm, count: bool) {
    use hitindex::{GEN_SHIFT, SET_BITS, WAYS};
    const T2: R = 11;
    const _: () = assert!(16 * WAYS == 1 << 7);
    a.lsr_imm(true, 17, 16, GEN_SHIFT);
    let high = a.cbz_fwd(true, true, 17);
    a.ldr_uoff(8, T0, TBL, HostSlot::HitIndex.off());
    a.ldp(T1, 17, T0, -16);
    a.mul(true, 17, 16, 17);
    a.lsr_imm(true, 17, 17, 64 - SET_BITS);
    a.add_lsl(true, 17, T0, 17, 7);
    a.eor_lsl(true, T1, 16, T1, GEN_SHIFT);
    let mut found = Vec::with_capacity(WAYS);
    for w in 0..WAYS {
        a.ldp(T0, T2, 17, 16 * w as i32);
        a.eor(true, T0, T0, T1);
        // (the last way's CBNZ leaves for the miss path)
        found.push(a.cbz_fwd(true, w + 1 == WAYS, T0));
    }
    let none = found.pop().expect("WAYS ways");
    let here = a.pos();
    for f in found {
        a.fix_bcond(f, here);
    }
    if count {
        ic::count(a, &ic::STUB_INDEX_HITS);
    }
    a.br(T2);
    let here = a.pos();
    a.fix_bcond(none, here);
    a.fix_bcond(high, here);
}

/// The in-emulator byte (`CpuState::pending` byte 1) cleared on the way into native code:
/// under `split_exact` a release store (STLURB, FEAT_LRCPC2) ordered after every earlier guest
/// access, which pairs with the stopper's acquire load of the byte (`mem::all_stopped`); else
/// a plain STRB.
fn entry_byte(a: &mut Asm, split_exact: bool) {
    if split_exact {
        a.stlur(1, 31, ST, off::PENDING as i32 + 1);
    } else {
        a.str_uoff(1, 31, ST, off::PENDING + 1);
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "one per Config field the stubs depend on and the host's trap enables, as at both callers"
)]
fn build_stubs(
    cache: &mut CodeCache,
    inline_ret: bool,
    ec_count_off: u32,
    keep_ring: bool,
    count: bool,
    ret_slot: bool,
    native_fpcr: bool,
    fold: bool,
    fp_exceptions: bool,
    hw: u32,
    split_exact: bool,
    split_dmb: bool,
    ring2: bool,
    afp: bool,
    carrier: bool,
    mode: FpMode,
    probe: bool,
    reclaim: bool,
    stub_mat: bool,
    no_ec_map: bool,
) -> Stubs {
    debug_assert!(
        split_dmb || !split_exact || crate::mem::split_asym(),
        "stubs without the native-return DMB while stoppers make no barrier"
    );
    let scrub = MUTATE.load(std::sync::atomic::Ordering::Relaxed) != 0;
    #[cfg(feature = "test-hooks")]
    let widen = if split_exact {
        SPLIT_WIDEN
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(0xffff)
    } else {
        0
    };
    #[cfg(not(feature = "test-hooks"))]
    let widen = 0u32;
    let base = cache.cursor();
    let mut a = Asm::new();
    let fpcr = a.pos();
    fpcr_stub(&mut a, native_fpcr, fold, hw, afp, mode);
    // enter(state x0, host x1, data x2, ring x3, ic_miss x4) -> exit code
    let enter = a.pos();
    a.sub_imm(true, a64::SP, a64::SP, FRAME);
    for (k, r) in [19u32, 21, 23, 25, 27, 29].iter().enumerate() {
        a.stp(*r, r + 1, a64::SP, 16 * k as i32);
    }
    for (k, v) in [8u32, 10, 12, 14].iter().enumerate() {
        a.stp_d(*v, v + 1, a64::SP, 96 + 16 * k as i32);
    }
    a.str_uoff(8, 4, a64::SP, FRAME_IC_MISS);
    a.mov(true, ST, 0);
    // host_sp: where the guest-fault handler resumes (fault_epilogue)
    a.add_imm(true, 16, a64::SP, 0);
    a.str_uoff(8, 16, ST, off::HOST_SP);
    a.mov(true, TBL, 2);
    a.mov(true, 16, 1);
    a.mov(true, RING, 3);
    fpsr_from_mxcsr(&mut a);
    // FPCR = MXCSR's controls (x30, the run loop's return address, is in the frame; x16, the
    // host code to enter, kept in x0, which reload_all sets next)
    a.mov(true, 0, 16);
    a.ldr_uoff(4, 16, ST, off::MXCSR);
    let here = a.pos();
    a.bl_rel(fpcr as i64 - here as i64);
    a.mov(true, 16, 0);
    reload_all(&mut a);
    if scrub {
        // (x9 holds mxcsr's flags; x10/x11 FPSR's earlier sticky flags, left by Rust code;
        // x16/x17 are set next; x30 is the run loop's return address)
        scrub_for_mutants(&mut a, &[10, 11, 12, 30]);
    }
    // x16 = the guest target, as the indirect stub leaves it: a table entry may be ec_call
    // (ARM64EC targets), which reads it
    a.mov(true, 17, 16);
    a.ldr_uoff(8, 16, ST, off::RIP);
    if carrier {
        // NZCV-CARRIER: the run loop left the flags in kind NZCV (`FlagState::to_nzcv`); the
        // block entry finds them in host NZCV
        a.msr_nzcv(FS2);
    }
    a.br(17);

    // exit: x16 = guest rip, x17 = reason
    let exit = a.pos();
    a.str_uoff(8, 16, ST, off::RIP);
    if keep_ring {
        // Config::call_cont (x86-emulator.md 10.47): the return ring's cursor, for the next
        // entry. A return whose prediction an exit lost would translate a new block from the
        // middle of its caller's (the first call of every callee exits to translate it).
        a.str_uoff(8, RING, ST, off::JIT_RING);
    }
    spill_all(&mut a);
    a.mov(true, 0, 17);
    // fault_epilogue: x0 = exit code, sp = the enter frame (set by the guest-fault handler)
    let epilogue = a.pos();
    a.str_uoff(8, 31, ST, off::HOST_SP); // Rt 31 = xzr: HOST_SP = 0, not in generated code
    fpsr_to_mxcsr(&mut a);
    fpcr_host(&mut a, mode);
    for (k, r) in [19u32, 21, 23, 25, 27, 29].iter().enumerate() {
        a.ldp(*r, r + 1, a64::SP, 16 * k as i32);
    }
    for (k, v) in [8u32, 10, 12, 14].iter().enumerate() {
        a.ldp_d(*v, v + 1, a64::SP, 96 + 16 * k as i32);
    }
    a.add_imm(true, a64::SP, a64::SP, FRAME);
    a.ret();

    // helper: T0 = fn(state, T1); all guest state is spilled before and reloaded after
    // helper_fp: the same, with FPSR's flags stored to mxcsr before and loaded from it after
    // (the interpreter sees and updates MXCSR's flags in the state)
    // Both run the Rust function under the host's default FPCR ([`fpcr_stub`]): the guest's
    // (MXCSR's controls, or the default inside a translated x87 run) is kept in x29's slot of
    // the frame (x29 is not restored from it) and put back after, unless the helper changed
    // MXCSR's controls (LDMXCSR, FXRSTOR, XRSTOR: helper_fp): then the new controls'.
    let helper_fp = a.pos();
    a.stp_pre(29, 30, a64::SP, -16);
    spill_all(&mut a);
    a.mov(true, 1, T1);
    a.mov(true, 16, T0);
    fpsr_to_mxcsr(&mut a);
    // [sp] = FPCR | MXCSR's bits 6..15 << 32 (DAZ, the masks, RC, FTZ; x2/x3: guest
    // registers, spilled)
    a.mrs_fpcr(2);
    let z = a.cbz_fwd(true, false, 2);
    a.msr_fpcr(31);
    let here = a.pos();
    a.fix_bcond(z, here);
    if mode == FpMode::Afpcr {
        afpcr_host(&mut a, 3);
    }
    a.ldr_uoff(4, 3, ST, off::MXCSR);
    assert!(a.and_imm(false, 3, 3, 0xffc0));
    a.orr_lsl(true, 2, 2, 3, 32);
    a.str_uoff(8, 2, a64::SP, 0);
    a.mov(true, 0, ST);
    a.blr(16);
    // (x0 survives: fpsr_from_mxcsr uses x9-x11, the FPCR code x2-x4 and x16/x17)
    fpsr_from_mxcsr(&mut a);
    a.ldr_uoff(8, 2, a64::SP, 0);
    a.ldr_uoff(4, 16, ST, off::MXCSR);
    assert!(a.and_imm(false, 3, 16, 0xffc0));
    a.lsr_imm(true, 4, 2, 32);
    a.cmp(false, 3, 4);
    let changed = a.bcond_fwd(Cond::Ne);
    assert!(a.and_imm(true, 2, 2, 0xffff_ffff));
    let z_fp = a.cbz_fwd(true, false, 2);
    a.msr_fpcr(2);
    if mode == FpMode::Afpcr {
        afpcr_follow(&mut a, 2, 3, 4);
    }
    let to_ret = a.bcond_fwd(Cond::Al);
    let here = a.pos();
    a.fix_bcond(changed, here);
    a.bl_rel(fpcr as i64 - here as i64);
    let to_ret2 = a.bcond_fwd(Cond::Al);
    let helper = a.pos();
    a.stp_pre(29, 30, a64::SP, -16);
    spill_all(&mut a);
    a.mov(true, 1, T1);
    a.mov(true, 16, T0);
    // (helper: no float work, which goes through helper_fp; only a directed RMode or a trap
    // enable (bits 8..23) is undone, FZ stays: an MSR FPCR costs ~30 ns. So does FZ16, bit
    // 19, which Config::native_fpcr sets for MXCSR.DAZ: no MSR under FTZ|DAZ either.)
    let undone = |a: &mut Asm| {
        assert!(a.and_imm(true, 3, 2, 0xff_ff00));
        if native_fpcr {
            assert!(a.and_imm(true, 3, 3, !(1 << 19)));
        }
    };
    a.mrs_fpcr(2);
    a.str_uoff(8, 2, a64::SP, 0);
    undone(&mut a);
    let z = a.cbz_fwd(true, false, 3);
    a.msr_fpcr(31);
    let here = a.pos();
    a.fix_bcond(z, here);
    a.mov(true, 0, ST);
    a.blr(16);
    a.ldr_uoff(8, 2, a64::SP, 0);
    undone(&mut a);
    let z = a.cbz_fwd(true, false, 3);
    a.msr_fpcr(2);
    let here = a.pos();
    a.fix_bcond(z, here);
    a.fix_bcond(to_ret, here);
    a.fix_bcond(to_ret2, here);
    a.fix_bcond(z_fp, here);
    a.mov(true, T0, 0);
    reload_all(&mut a);
    if scrub {
        // (x0-x8, x13-x15 and v0-v15 were just reloaded, T0 = x9 is the result, x30 is
        // restored next)
        scrub_for_mutants(&mut a, &[T1, 11, 12, 16, 17]);
    }
    // x29 is the guest RBP (just reloaded: a helper may have written it); restore only lr
    a.ldr_uoff(8, 30, a64::SP, 8);
    a.add_imm(true, a64::SP, a64::SP, 16);
    a.ret();

    // ec_call: x16 = ARM64EC target, x64 return address at [RSP]. Pop it into lr, x4 = the
    // stack arguments, x9 = target, sp = RSP, and enter the entry thunk; the thunk returns
    // through RetToEntryThunk -> resume. host_sp moves to saved_sp meanwhile (so a fault in
    // native code is not taken for a guest fault, and resume knows where the frame is).
    let ec_call = a.pos();
    if carrier {
        // NZCV-CARRIER: entered from block edges (the carrier): its record form first
        a.mrs_nzcv(FS2);
        a.movz(true, FOP, crate::flags::NZCV_OP as u32, 0);
    }
    // a pending suspend request (CpuState::pending) is served before native code runs: the
    // guest is at the callee's first instruction (return address pushed), a consistent state
    a.ldr_uoff(1, 17, ST, off::PENDING);
    let pending = a.cbz_fwd(false, true, 17);
    // R10 (x4) is replaced by the stack-argument pointer below: kept in x12 (scratch) for the
    // late check's way back
    a.mov(true, 12, 4);
    a.ldursw(17, 16, -4);
    let no_thunk = a.tbz_fwd(false, 17, 0);
    a.add(true, 17, 16, 17);
    a.sub_imm(true, 17, 17, 1);
    // RSP 16-byte aligned at the callee's entry (x64 code that called with a misaligned stack:
    // hand-written asm and some runtimes; x86 does not care, but entry thunks need an aligned sp and
    // macOS checks sp alignment): leave the return address on the stack, enter with sp = RSP
    // and lr = an x64 `ret` outside EC code (data::X64_RET), which the thunk returns to.
    let misaligned = a.tbz_fwd(false, GP[4], 3);
    let aligned = a.pos();
    a.ldr_post(30, GP[4], 8);
    a.mov(true, 4, GP[4]);
    let to_thunk = a.pos();
    // the lazy flags to the state, which resume loads again: x6/x7 are volatile in the ARM64EC
    // mapping and x13/x14 are only kept out of compiled ARM64EC code (Wine's syscall return
    // leaves the unix side's values there: a game's save_cf saw kinds out of range)
    a.stp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.stp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    a.mov(true, 9, 16);
    a.ldr_uoff(8, 16, ST, off::HOST_SP);
    a.str_uoff(8, 16, ST, off::SAVED_SP);
    if keep_ring {
        // (the resume stub pops the call's ring entry at this cursor)
        a.str_uoff(8, RING, ST, off::JIT_RING);
    }
    a.str_uoff(8, 31, ST, off::HOST_SP); // Rt 31 = xzr: HOST_SP = 0, not in generated code
    let mut own_resume = Vec::new();
    if reclaim {
        own_resume.push(park_mark(&mut a, 16));
    }
    // not emulating while native code runs; under split_exact a release store (STLURB): a
    // stopper that loads the byte 0 (acquire, mem::all_stopped) then reads the thread's guest
    // stores before it, so its read of a split operand misses no earlier locked increment
    entry_byte(&mut a, split_exact);
    // A suspension that arrived after the check above but before the flag was cleared was
    // only recorded (the handler saw "emulating"): look again now that a new one goes straight
    // to Wine. Without this the native callee (an untimed wait) ran with the request unserved,
    // and the suspender's GetThreadContext waited for ever (Firefox's UI thread at close,
    // F-new-ffx; probe suspwait).
    a.ldr_uoff(1, 16, ST, off::PENDING);
    let late = a.cbz_fwd(false, true, 16);
    if ec_count_off != 0 {
        // boundary counter (Config::ec_count_off), only on the way into the thunk: x16 (the
        // pending byte, 0 here) and x12 (R10's copy, needed only by the late path) are free
        a.ldr_uoff(8, 16, ST, ec_count_off);
        a.ldr_uoff(8, 12, 16, 0);
        a.add_imm(true, 12, 12, 1);
        a.str_uoff(8, 12, 16, 0);
    }
    if afp {
        // Config::afp: the native callee runs without AH, FIZ and NEP (and the trap enables);
        // the resume stub's compare sees AH gone and rebuilds FPCR from MXCSR
        a.mrs_fpcr(16);
        assert!(a.and_imm(true, 16, 16, !7));
        assert!(a.and_imm(true, 16, 16, !0xff00));
        a.msr_fpcr(16);
    } else if hw != 0 {
        // Config::fp_exceptions' hardware path: the native callee runs without the trap
        // enables (as i386's ncall, ncall_enables_off), so its own float exceptions do not trap
        // (a SIGILL and fault.rs's Clear each, re-armed by the fold at every return: a storm in
        // an unmasked thread calling native float code). The resume stub's compare sees FPCR
        // changed and rebuilds it from MXCSR. Masked threads: MRS, AND, CBZ (x16 and x12 free
        // here, as above).
        a.mrs_fpcr(16);
        assert!(a.and_imm(true, 12, 16, 0xff00));
        let none = a.cbz_fwd(true, false, 12);
        assert!(a.and_imm(true, 16, 16, !0xff00));
        a.msr_fpcr(16);
        let here = a.pos();
        a.fix_bcond(none, here);
    }
    a.mov_sp(a64::SP, GP[4]);
    a.br(17);
    // back into the emulator at the callee's first instruction, as the check above would have
    // left: emulating again, the host frame back, RSP before the pop (x4 = RSP + 8 on both
    // paths), R10 restored, x16 = the target
    let here = a.pos();
    a.fix_bcond(late, here);
    a.movz(false, 16, 1, 0);
    a.str_uoff(1, 16, ST, off::PENDING + 1);
    if split_dmb || reclaim {
        // (mem::stop_world read the byte clear: the stop flag before the run loop's load;
        // Config::cache_reclaim: Jit::reclaim read it clear and emptied the ring, which the run
        // loop's code reads after this)
        a.dmb_ish();
    }
    a.ldr_uoff(8, 16, ST, off::SAVED_SP);
    a.str_uoff(8, 16, ST, off::HOST_SP);
    a.str_uoff(8, 31, ST, off::SAVED_SP);
    a.sub_imm(true, GP[4], 4, 8);
    a.mov(true, 4, 12);
    a.mov(true, 16, 9);
    let here = a.pos();
    a.fix_bcond(pending, here);
    a.movz(true, 17, EXIT_DISPATCH as u32, 0);
    let p = a.pos();
    a.b(p, exit);
    let here = a.pos();
    a.fix_tbz(misaligned, here);
    a.ldr_uoff(8, 30, TBL, data::X64_RET);
    let no_stub = a.cbz_fwd(true, false, 30);
    a.fix_bcond(no_stub, aligned);
    a.add_imm(true, 4, GP[4], 8);
    let p = a.pos();
    a.b(p, to_thunk);
    // no entry thunk: a RET into ARM64EC code (an exit thunk's continuation after a callback,
    // recognised by [RSP-8] == target) leaves generated code for good: registers are already
    // in the ARM64EC mapping; the host frames below are abandoned (continuation style).
    let here = a.pos();
    a.fix_tbz(no_thunk, here);
    if inline_ret {
        a.ldur(8, 17, GP[4], -8);
        a.cmp(true, 17, 16);
        let not_ret = a.bcond_fwd(Cond::Ne);
        // not emulating from here on: the run loop that set the flag is abandoned and
        // never restores it, and a stale flag defers Wine's SIGUSR1 (suspends, system APCs);
        // a release store under split_exact, as ec_call's
        if reclaim {
            // (the rest of this path runs in this cache: kept while the flag reads clear)
            own_resume.push(park_mark(&mut a, 17));
        }
        entry_byte(&mut a, split_exact);
        // a suspension recorded between the check above and the clear: serve it from the run
        // loop (as ec_call's late check; F-new-ffx)
        a.ldr_uoff(1, 17, ST, off::PENDING);
        let late = a.cbz_fwd(false, true, 17);
        a.str_uoff(8, 31, ST, off::HOST_SP); // Rt 31 = xzr: HOST_SP = 0, not in generated code
        if afp {
            // (Config::afp: and without AH, FIZ and NEP, as the thunk path above)
            a.mrs_fpcr(17);
            assert!(a.and_imm(true, 17, 17, !7));
            assert!(a.and_imm(true, 17, 17, !0xff00));
            a.msr_fpcr(17);
        } else if hw != 0 {
            // ARM64EC code from here on runs without the trap enables, as the thunk path above;
            // the next entry into generated code sets FPCR from MXCSR.
            // x17 (0 here) and x12 (a copy of R10, which x4 still holds) are free
            a.mrs_fpcr(17);
            assert!(a.and_imm(true, 12, 17, 0xff00));
            let none = a.cbz_fwd(true, false, 12);
            assert!(a.and_imm(true, 17, 17, !0xff00));
            a.msr_fpcr(17);
            let here = a.pos();
            a.fix_bcond(none, here);
        }
        // the lazy flags to the state, as the thunk path above (the next resume loads them)
        a.stp(FOP, FRES, ST, off::FLAGS_OP as i32);
        a.stp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
        a.mov_sp(a64::SP, GP[4]);
        if carrier {
            a.msr_nzcv(FS2);
        }
        a.br(16);
        let here = a.pos();
        a.fix_bcond(late, here);
        // (emulating again; the exit below with x16 = the continuation, HOST_SP intact)
        a.movz(false, 17, 1, 0);
        a.str_uoff(1, 17, ST, off::PENDING + 1);
        if split_dmb || reclaim {
            a.dmb_ish();
        }
        let here = a.pos();
        a.fix_bcond(not_ret, here);
    }
    a.movz(true, 17, EXIT_DISPATCH as u32, 0);
    let p = a.pos();
    a.b(p, exit);

    // indirect: x16 = guest target; look up the table, else (ARM64EC code -> ec_call) exit.
    // x16 = 0 always misses (slot 0's empty key is 1): the dispatcher raises the guest's
    // access violation.
    let indirect = a.pos();
    if ring2 {
        // Config::dispatch2 (ring_layout): a pop past the ring's top read the sentinel, whose
        // host is here
        ring2_clamp(&mut a, carrier);
    }
    if count {
        ic::count(&mut a, &ic::STUB_PROBES);
    }
    a.eor_lsr(true, 17, 16, 16, 12);
    let ok = a.and_imm(true, 17, 17, (1 << data::TABLE_BITS) - 1);
    debug_assert!(ok);
    a.add_lsl(true, 17, TBL, 17, 4);
    a.ldp(T0, T1, 17, data::TABLE as i32);
    // (NZCV-CARRIER: the stub is transfer code, NZCV untouched)
    let miss = if carrier {
        a.eor(true, 17, T0, 16);
        a.cbz_fwd(true, true, 17)
    } else {
        a.cmp(true, T0, 16);
        a.bcond_fwd(Cond::Ne)
    };
    a.br(T1);
    let here = a.pos();
    a.fix_bcond(miss, here);
    if probe {
        hit_index_probe(&mut a, count);
    }
    if !no_ec_map {
        // EC bitmap (if any): bit (target >> 12) of the byte map (omitted on `bits32` under
        // `Config::ic_miss_trim`, i386 WoW64 never has ARM64EC code)
        a.ldr_uoff(8, 17, TBL, data::EC_MAP);
        let no_map = a.cbz_fwd(true, false, 17);
        a.lsr_imm(true, T0, 16, 47);
        let high = a.cbz_fwd(true, true, T0);
        a.lsr_imm(true, T0, 16, 15);
        a.ldr_reg(1, T0, 17, T0, false);
        a.ubfx(true, T1, 16, 12, 3);
        a.lsrv(false, T0, T0, T1);
        let not_ec = a.tbz_fwd(false, T0, 0);
        // ARM64EC code: enter it in the table with ec_call as its host code, so the next indirect
        // call or jump there (an IAT call: SQLite's malloc/free/memcpy) is one table hit instead of
        // a miss plus a sparse bitmap load, which stalled on TLB misses. One 16-byte STP is
        // single-copy atomic (FEAT_LSE2) for lock-free readers; `Jit::invalidate` drops these
        // entries when their code goes away (unmapped EC pages). The host is the current cache's
        // ec_call (HostSlot::EcCall), not this one's own: a thread still in a retired block's tail
        // runs a retired cache's stub after the replacement cleared the table, and an entry with
        // the retired ec_call was not one that the dispatcher's lock-free path turned away
        // (FLK2).
        a.eor_lsr(true, 17, 16, 16, 12);
        let ok = a.and_imm(true, 17, 17, (1 << data::TABLE_BITS) - 1);
        debug_assert!(ok);
        a.add_lsl(true, 17, TBL, 17, 4);
        a.ldr_uoff(8, T0, TBL, HostSlot::EcCall.off());
        a.stp(16, T0, 17, data::TABLE as i32);
        let p = a.pos();
        a.b(p, ec_call);
        let here = a.pos();
        a.fix_bcond(no_map, here);
        a.fix_bcond(high, here);
        a.fix_tbz(not_ec, here);
    }
    if carrier {
        // (into Rust: the carrier's record form, written whether or not the flags are live:
        // a ring or inline-RET miss with the flags dead, x64 under x64_flags_calls off, leaves
        // the dead carrier as its record, FLAGS-CONTRACT.md §3)
        a.mrs_nzcv(FS2);
        a.movz(true, FOP, crate::flags::NZCV_OP as u32, 0);
    }
    a.movz(true, 17, EXIT_DISPATCH as u32, 0);
    let p = a.pos();
    a.b(p, exit);

    // resume: from RetToEntryThunk with x28 = state, x30 = guest RIP, sp = guest RSP, guest
    // registers in place (ARM64EC mapping = ours). Back onto the host frame, then dispatch.
    let resume = a.pos();
    for at in own_resume {
        let mut w = Asm::new();
        w.adr(at.1, resume as i64 - at.0 as i64);
        a.patch(at.0, w.code[0]);
    }
    a.mov_sp(GP[4], a64::SP);
    // the flags as ec_call (or the run loop's exit) left them in the state
    a.ldp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.ldp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    if widen == 0 {
        a.movz(false, 16, 1, 0);
        a.str_uoff(1, 16, ST, off::PENDING + 1); // emulating again
    }
    if (split_dmb || reclaim) && widen == 0 {
        // back from native code under Config::split_lock_exact: a stopper that read the byte
        // clear took this thread as stopped; its kick and stop flag before this thread's next
        // block entry (store-load order, mem::stop_world). Config::cache_reclaim: a reclaimer
        // that read it clear emptied the ring (Jit::reclaim), whose pop comes next
        a.dmb_ish();
    }
    a.ldr_uoff(8, TBL, ST, off::JIT_DATA);
    a.ldr_uoff(8, RING, ST, off::JIT_RING);
    a.ldr_uoff(8, 16, ST, off::SAVED_SP);
    a.str_uoff(8, 16, ST, off::HOST_SP);
    a.str_uoff(8, 31, ST, off::SAVED_SP);
    a.mov_sp(a64::SP, 16);
    // (SPLIT_WIDEN, a test's mutation: the kick first, the byte stored after the spin)
    let widened = (widen != 0).then(|| {
        a.ldr_uoff(1, 17, ST, off::PENDING);
        let kicked = a.cbz_fwd(false, true, 17);
        a.movz(false, 17, widen, 0);
        let top = a.pos();
        a.sub_imm(false, 17, 17, 1);
        let back = a.cbz_fwd(false, true, 17);
        a.fix_bcond(back, top);
        a.movz(false, 17, 1, 0);
        a.str_uoff(1, 17, ST, off::PENDING + 1);
        kicked
    });
    // `Config::native_fpcr` (audit A2) or `Config::fp_exceptions`: did
    // the callee change FPCR's bits 8..24 (the trap enables, FZ16, RMode, FZ)? They are what
    // fpcr_stub last set (generated code leaves an x87 zone before any way into ec_call, and
    // helpers put back the FPCR they found): one compare with the word it keeps says so. The
    // hooked MXCSR setter (pe/xtajit64.c: what an ARM64EC CRT's _controlfp reaches) stores
    // state::FPCR_GIVEN_STALE there, which no FPCR equals: the compare fires and the fold below
    // takes MXCSR as it stands.
    // (Config::afp: AH joins the compare as bit 17, which fpcr_stub's word always has)
    let fold = fold.then(|| {
        a.mrs_fpcr(17);
        if afp {
            a.ubfx(true, 16, 17, 1, 1);
        }
        a.ubfx(true, 17, 17, 8, 17);
        if afp {
            a.bfi(true, 17, 16, 17, 1);
        }
        a.ldr_uoff(4, 16, ST, off::PENDING + crate::state::PENDING_FPCR as u32);
        a.cmp(false, 17, 16);
        (a.bcond_fwd(Cond::Ne), a.pos())
    });
    a.mov(true, 16, 30);
    if ret_slot {
        // the return address back where the x64 RET semantics leave it ([RSP-8], below RSP:
        // dead to x64 code), as ec_call's RET check for ARM64EC continuations reads it
        a.stur(8, 16, GP[4], -8);
    }
    // The call that reached ec_call pushed (return address, host continuation) on the ring
    // and entered the stub with a BL, so the host return stack still predicts that
    // continuation: pop the ring and RET there (no table lookup, no mispredicted BR).
    let (miss, other) = if carrier {
        // NZCV-CARRIER: back into x64 code, a block edge: the flags in host NZCV. The record
        // ec_call stored is of kind NZCV unless a nested run changed it: then a dispatch exit
        // at the return address (the run loop normalises); the ring compare leaves NZCV alone
        a.cmp_imm(true, FOP, crate::flags::NZCV_OP as u32);
        let other = a.bcond_fwd(Cond::Ne);
        a.msr_nzcv(FS2);
        a.ldp(T0, T1, RING, 0);
        a.eor(true, 17, T0, 16);
        (a.cbz_fwd(true, true, 17), Some(other))
    } else {
        a.ldp(T0, T1, RING, 0);
        a.cmp(true, T0, 16);
        (a.bcond_fwd(Cond::Ne), None)
    };
    if ring2 {
        // (ring_layout: a hit on the sentinel leaves the cursor past the top for the indirect
        // stub, its host, or the kicked exit below to clamp)
        a.add_imm(true, RING, RING, 16);
    } else {
        a.add_imm(true, 17, RING, 16);
        a.bfi(true, RING, 17, 0, 16);
    }
    // Config::split_lock_exact: the continuation may be a call continuation (Config::call_cont,
    // a NOP inside a block, no safe point), so a kick that a stopper sent while this thread was
    // in native code is looked at here, after the DMB above (or the stopper's barrier,
    // Config::split_asym): the run loop parks it (x16 = the return address).
    // The miss path below reaches a block entry, which looks itself.
    let kicked = (split_exact && widen == 0).then(|| {
        a.ldr_uoff(1, 17, ST, off::PENDING);
        a.cbz_fwd(false, true, 17)
    });
    a.ret_reg(T1);
    if let Some(kicked) = kicked {
        let here = a.pos();
        a.fix_bcond(kicked, here);
        if ring2 {
            // (a hit on the sentinel: this exit, not its host, is where the cursor comes back)
            ring2_clamp(&mut a, carrier);
        }
        a.movz(true, 17, EXIT_DISPATCH as u32, 0);
        let p = a.pos();
        a.b(p, exit);
    }
    if let Some(kicked) = widened {
        // (SPLIT_WIDEN: kicked before the ring was popped; the byte, then the exit at the
        // return address)
        let here = a.pos();
        a.fix_bcond(kicked, here);
        a.movz(false, 17, 1, 0);
        a.str_uoff(1, 17, ST, off::PENDING + 1);
        a.mov(true, 16, 30);
        a.movz(true, 17, EXIT_DISPATCH as u32, 0);
        let p = a.pos();
        a.b(p, exit);
    }
    let here = a.pos();
    a.fix_bcond(miss, here);
    let p = a.pos();
    a.b(p, indirect);
    if let Some(other) = other {
        let here = a.pos();
        a.fix_bcond(other, here);
        a.movz(true, 17, EXIT_DISPATCH as u32, 0);
        let p = a.pos();
        a.b(p, exit);
    }
    if let Some((changed, back)) = fold {
        // The callee changed them (w17 = FPCR >> 8, w16 = the word): with native_fpcr each of
        // RMode (bits 14..15 here), FZ (16) and FZ16 (11) that differs becomes MXCSR's RC (the
        // two bits swapped), FTZ or DAZ, as crate::interp::mxcsr_with_fpcr_ctl says; then
        // fpcr_stub makes FPCR that MXCSR's (a trap enable the callee left goes, and an enable
        // that a trap in native code cleared, IDE of FTZ alone or the hardware path's, is back)
        // and renews the word. A word with bit 31 set is state::FPCR_GIVEN_STALE (a real one
        // has 17 bits): MXCSR stands and only the rebuild runs, as it always does without
        // native_fpcr.
        // x9-x12 are scratch here as in ec_call; x30, the guest return address, waits in x12.
        let here = a.pos();
        a.fix_bcond(changed, here);
        a.mov(true, 12, 30);
        a.ldr_uoff(4, 9, ST, off::MXCSR);
        if native_fpcr {
            let stale = a.tbz_fwd(true, 16, 31);
            a.eor(false, 10, 17, 16);
            assert!(a.tst_imm(false, 10, 0xc000));
            let rc_same = a.bcond_fwd(Cond::Eq);
            a.ubfx(false, 11, 17, 15, 1);
            a.bfi(false, 9, 11, 13, 1);
            a.ubfx(false, 11, 17, 14, 1);
            a.bfi(false, 9, 11, 14, 1);
            let here = a.pos();
            a.fix_bcond(rc_same, here);
            let fz_same = a.tbz_fwd(false, 10, 16);
            a.ubfx(false, 11, 17, 16, 1);
            a.bfi(false, 9, 11, 15, 1);
            let here = a.pos();
            a.fix_tbz(fz_same, here);
            let fz16_same = a.tbz_fwd(false, 10, 11);
            a.ubfx(false, 11, 17, 11, 1);
            a.bfi(false, 9, 11, 6, 1);
            let here = a.pos();
            a.fix_tbz(fz16_same, here);
            a.str_uoff(4, 9, ST, off::MXCSR);
            let here = a.pos();
            a.fix_tbz(stale, here);
        }
        a.mov(false, 16, 9);
        let here = a.pos();
        a.bl_rel(fpcr as i64 - here as i64);
        a.mov(true, 30, 12);
        // DAZ without FTZ now, or (`Config::fp_exceptions`) an exception class unmasked:
        // generated code is left for the interpreter (Jit::run), as a translated LDMXCSR that
        // sets it leaves; the guest is at the return address
        let unmasked = fp_exceptions.then(|| {
            assert!(a.orr_imm(false, 10, 9, 0xffff_e07f));
            a.add_imm(false, 10, 10, 1);
            a.cbz_fwd(false, true, 10)
        });
        let ftz = a.tbz_fwd(true, 9, 15);
        let no_daz = a.tbz_fwd(false, 9, 6);
        let leave = a.pos();
        if let Some(u) = unmasked {
            a.fix_bcond(u, leave);
        }
        a.mov(true, 16, 30);
        if ret_slot {
            a.stur(8, 16, GP[4], -8);
        }
        a.movz(true, 17, EXIT_DISPATCH as u32, 0);
        let p = a.pos();
        a.b(p, exit);
        let here = a.pos();
        a.fix_tbz(ftz, here);
        a.fix_tbz(no_daz, here);
        let p = a.pos();
        a.b(p, back);
    }

    // ncall (T1, native.rs; i386 guests): x16 = function, x17 = context. Store the 8 guest
    // GPRs, the lazy flags and XMM0-7 to the state, call f(state, ESP, ECX, EDX, context);
    // T0 = code, T1 = value. Afterwards only what the Apple ABI lets the callee clobber is
    // reloaded (EAX, ECX, EDX, ESP, the flags registers, v0-v7); EBX/EBP/ESI/EDI live in
    // callee-saved registers. sp is saved in `saved_sp` for the landing pad (i386 has no
    // inline ARM64EC calls, which use it on x64).
    let ncall = a.pos();
    a.stp_pre(29, 30, a64::SP, -16);
    a.stp_pre(TBL, RING, a64::SP, -16);
    for k in (0..8).step_by(2) {
        a.stp(GP[k], GP[k + 1], ST, (off::GPR + 8 * k as u32) as i32);
    }
    a.stp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.stp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    for k in (0..8).step_by(2) {
        a.stp_q(k, k + 1, ST, (off::XMM + 16 * k) as i32);
    }
    // the native function runs without FPCR.IDE (MXCSR.FTZ alone's trap, jit::fpcr_stub;
    // RMode and FZ, MXCSR's controls, stay); the guest's FPCR is kept below saved_sp and put
    // back by ncall_reload (the landing pad's way too), so whatever the function leaves in
    // FPCR (an MXCSR change of its own) is undone at its return
    a.mov(true, 4, 17);
    a.mrs_fpcr(17);
    a.stp_pre(17, 31, a64::SP, -16);
    ncall_enables_off(&mut a, hw, afp);
    a.add_imm(true, T0, a64::SP, 0);
    a.str_uoff(8, T0, ST, off::SAVED_SP);
    a.mov(true, 3, GP[2]);
    a.mov(true, 2, GP[1]);
    a.mov(true, 1, GP[4]);
    a.mov(true, 0, ST);
    a.blr(16);
    a.str_uoff(8, 31, ST, off::SAVED_SP); // Rt 31 = xzr
    a.mov(true, T0, 0);
    a.mov(true, T1, 1);
    let ncall_reload = a.pos();
    a.ldp(GP[0], GP[1], ST, off::GPR as i32);
    a.ldr_uoff(8, GP[2], ST, off::GPR + 16);
    a.ldr_uoff(8, GP[4], ST, off::GPR + 32);
    a.ldp(FOP, FRES, ST, off::FLAGS_OP as i32);
    a.ldp(FS1, FS2, ST, off::FLAGS_SRC1 as i32);
    for k in (0..8).step_by(2) {
        a.ldp_q(k, k + 1, ST, (off::XMM + 16 * k) as i32);
    }
    // the guest's FPCR back (no flags touched), and AFPCR from it: a callback into x64 code
    // from the callee left AFPCR at the host default
    a.ldp_post(16, 17, a64::SP, 16);
    a.mrs_fpcr(17);
    a.eor(true, 17, 17, 16);
    let same = a.cbz_fwd(true, false, 17);
    a.msr_fpcr(16);
    let here = a.pos();
    a.fix_bcond(same, here);
    if mode == FpMode::Afpcr {
        afpcr_follow(&mut a, 16, 16, 17);
    }
    a.ldp_post(TBL, RING, a64::SP, 16);
    // x29 is the guest EBP (callee-saved, or reloaded by the landing pad): only lr
    a.ldr_uoff(8, 30, a64::SP, 8);
    a.add_imm(true, a64::SP, a64::SP, 16);
    a.ret();
    // landing pad: sp = saved_sp, x28 = state (set by the fault handler); the callee may have
    // clobbered callee-saved registers mid-function: reload the guest's from the state
    let ncall_landing = a.pos();
    a.str_uoff(8, 31, ST, off::SAVED_SP);
    a.movz(true, T0, native::NATIVE_DECLINE as u32, 0);
    a.movz(true, T1, 0, 0);
    a.ldr_uoff(8, GP[3], ST, off::GPR + 24);
    a.ldp(GP[4], GP[5], ST, (off::GPR + 32) as i32);
    a.ldp(GP[6], GP[7], ST, (off::GPR + 48) as i32);
    let p = a.pos();
    a.b(p, ncall_reload);

    // ncall_leaf (native.rs NativeBind::leaf; i386): the same call for functions that read no
    // guest state but their arguments and keep v0-v7. The 8 guest GPRs are stored (the landing
    // pad's restart point) and nothing is reloaded on return: EAX/ECX/EDX are volatile across
    // a Windows call, ESP waits in x19 and lr in x20 (callee-saved; guest r12/r13, unused by
    // i386 code), the lazy flags become "materialized" (unspecified after a call, still valid).
    // A decline puts EAX/ECX/EDX back for the x86 body. saved_sp | 1 marks the leaf frame.
    let ncall_leaf = a.pos();
    for k in (0..8).step_by(2) {
        a.stp(GP[k], GP[k + 1], ST, (off::GPR + 8 * k as u32) as i32);
    }
    a.str_uoff(8, 30, ST, off::GPR + 8 * 13);
    // FPCR.IDE off for the call, as ncall; the guest's FPCR pushed below saved_sp (the
    // landing pad returns to it too) and put back at leaf_join
    a.mov(true, 4, 17);
    a.mrs_fpcr(17);
    a.stp_pre(17, 31, a64::SP, -16);
    ncall_enables_off(&mut a, hw, afp);
    a.add_imm(true, T0, a64::SP, 1);
    a.str_uoff(8, T0, ST, off::SAVED_SP);
    a.mov(true, 19, GP[4]);
    a.mov(true, 20, 30);
    a.mov(true, 3, GP[2]);
    a.mov(true, 2, GP[1]);
    a.mov(true, 1, GP[4]);
    a.mov(true, 0, ST);
    a.blr(16);
    let leaf_join = a.pos();
    a.ldp_post(16, 17, a64::SP, 16);
    a.mrs_fpcr(17);
    a.eor(true, 17, 17, 16);
    let same = a.cbz_fwd(true, false, 17);
    a.msr_fpcr(16);
    let here = a.pos();
    a.fix_bcond(same, here);
    if mode == FpMode::Afpcr {
        // (as ncall_reload: a callback may have left AFPCR at the host default)
        afpcr_follow(&mut a, 16, 16, 17);
    }
    a.str_uoff(8, 31, ST, off::SAVED_SP);
    a.mov(true, T0, 0);
    a.mov(true, T1, 1);
    a.and_imm(false, 17, 0, 0xff);
    a.cmp_imm(false, 17, native::NATIVE_DECLINE as u32);
    let ok = a.bcond_fwd(Cond::Ne);
    a.ldp(GP[0], GP[1], ST, off::GPR as i32);
    a.ldr_uoff(8, GP[2], ST, off::GPR + 16);
    let here = a.pos();
    a.fix_bcond(ok, here);
    a.mov(true, GP[4], 19);
    a.mov(true, 30, 20);
    a.movz(true, FOP, flags::MATERIALIZED as u32, 0);
    a.ret();
    // leaf landing pad: sp = saved_sp & !1, x28 = state; callee-saved registers may be
    // mid-use by the callee: everything from the state and the data area pointers
    let ncall_leaf_landing = a.pos();
    for k in (0..8).step_by(2) {
        a.ldp(GP[k], GP[k + 1], ST, (off::GPR + 8 * k as u32) as i32);
    }
    a.mov(true, 19, GP[4]);
    a.ldr_uoff(8, 20, ST, off::GPR + 8 * 13);
    a.ldr_uoff(8, TBL, ST, off::JIT_DATA);
    a.ldr_uoff(8, RING, ST, off::JIT_RING);
    a.movz(true, 0, native::NATIVE_DECLINE as u32, 0);
    a.movz(true, 1, 0, 0);
    let p = a.pos();
    a.b(p, leaf_join);
    // Dynamic NZCV-CARRIER conversion stub (Config::carrier_dyn_ext): kept at the end
    // of the stub block (matching Stubs::list / STUB_NAMES) so fpcr stays directly before enter.
    let carrier_dyn = a.pos();
    translate::carrier_dyn_stub(&mut a);

    // OPT-X64 SAVECF_STUB: register-only dynamic CF save for DEC/INC.
    let save_cf = a.pos();
    translate::save_cf_stub(&mut a);

    // `Config::stub_mat`: pure-ARM64 lazy-flag materializer. Emitted last and
    // only when `stub_mat` is enabled so `stub_mat == false` omits `emit_stub_materialize` and
    // keeps block code byte-identical (note `enter` unconditionally reserves `FRAME_IC_MISS` with
    // `str x4` and +16 B `FRAME` for `Config::ic_callinl_deopt`). When disabled, `materialize`
    // sits at `a.pos()` (the end of the stub block, so `wall_tag` never matches it).
    let materialize = if stub_mat {
        emit_stub_materialize(&mut a, helper, scrub)
    } else {
        a.pos()
    };

    let at = cache.push(&a.code);
    debug_assert_eq!(at, base);
    if std::env::var_os("VMMATE_X86_JIT_DUMP").is_some() {
        eprintln!(
            "// stubs at {base:#x}: enter +{enter:#x} exit +{exit:#x} epilogue +{epilogue:#x} helper +{helper:#x} ec_call +{ec_call:#x} indirect +{indirect:#x} resume +{resume:#x} carrier_dyn +{carrier_dyn:#x} save_cf +{save_cf:#x} materialize +{materialize:#x} end +{:#x}",
            a.pos()
        );
    }
    Stubs {
        enter: base + enter,
        exit: base + exit,
        helper: base + helper,
        helper_fp: base + helper_fp,
        indirect: base + indirect,
        epilogue: base + epilogue,
        ec_call: base + ec_call,
        resume: base + resume,
        ncall: base + ncall,
        ncall_landing: base + ncall_landing,
        ncall_leaf: base + ncall_leaf,
        ncall_leaf_landing: base + ncall_leaf_landing,
        fpcr: base + fpcr,
        carrier_dyn: base + carrier_dyn,
        save_cf: base + save_cf,
        materialize: base + materialize,
        hw,
    }
}

/// `Config::stub_mat`: pure-ARM64 fast path for `HostSlot::Materialize`.
///
/// Register contract (matching `stubs.helper` + `helper_materialize`):
/// - Entry: `T0 (x9)` = `helper_materialize`, `T1 (x10)` = site, `FOP (x13)` / `FRES (x14)` /
///   `FS1 (x6)` / `FS2 (x7)` = lazy flags, `ST (x28)` = `&mut CpuState`, `LR (x30)` = return.
/// - Preserved on all paths: all guest `GP[0..16]` (including `R8..R15`), all `v0..v31`, `ST`,
///   `TBL`, `RING`, `SP`, `LR`, `FRES`, `FS1`, `FS2`, and host `FPCR`.
/// - Output on fast path: `[ST, #off::RFLAGS]` updated identically to `FlagState::rflags()`,
///   `FOP = flags::MATERIALIZED (0)`, `T0 = 0`, `ret`.
/// - Fallback (when `HELPER_PROFILE` is active, or for unhandled kinds/sizes/shift counts):
///   branches directly to `helper` with `T0` and `T1` untouched.
fn emit_stub_materialize(a: &mut Asm, helper: usize, scrub: bool) -> usize {
    use crate::flags::{ADD, DEC, INC, LOGIC, MATERIALIZED, NZCV, SAR, SHL, SHR, SUB};
    use crate::state::fl;

    let entry = a.pos();
    let mut fallbacks = Vec::new();
    let mut done_jumps = Vec::new();

    // Dynamic `HELPER_PROFILE` guard: before touching T0/T1, delegate to `helper` if profiling.
    a.mov_imm(
        true,
        16,
        &HELPER_PROFILE as *const std::sync::atomic::AtomicBool as u64,
    );
    a.ldr_uoff(1, 16, 16, 0);
    fallbacks.push(a.cbz_fwd(false, true, 16));

    // MATERIALIZED (`FOP & 0xff == 0`): no rflags change; clear FOP = 0, T0 = 0, ret.
    a.tst_imm(true, FOP, 0xff);
    let not_mat = a.bcond_fwd(Cond::Ne);
    a.movz(true, FOP, MATERIALIZED as u32, 0);
    a.movz(true, T0, 0, 0);
    if scrub {
        scrub_for_mutants(a, &[T1, 11, 12, 16, 17]);
    }
    a.ret();
    let here = a.pos();
    a.fix_bcond(not_mat, here);

    // Emit one arithmetic/logic/NZCV arm (32-bit or 64-bit).
    let emit_arith = |a: &mut Asm, kind: u64, size: u8, done_jumps: &mut Vec<usize>| {
        let op = (kind | (u64::from(size) << 8)) as u32;
        a.cmp_imm(true, FOP, op);
        let skip = a.bcond_fwd(Cond::Ne);
        let sf = size == 8;
        let keep_cf = matches!(kind, INC | DEC);
        a.ldr_uoff(8, T1, ST, off::RFLAGS);
        a.mov_imm(
            true,
            17,
            if keep_cf {
                fl::ARITH & !fl::CF
            } else {
                fl::ARITH
            },
        );
        a.bic(true, T1, T1, 17);
        match kind {
            NZCV => a.mov(true, 16, FS2),
            LOGIC => a.cmp_imm(sf, FRES, 0),
            SUB | DEC => a.cmp(sf, FS1, FS2),
            _ => a.cmn(sf, FS1, FS2),
        }
        if kind != NZCV {
            a.mrs_nzcv(16);
        }
        // ZF/SF (bits 6..7) from Z/N (bits 30..31).
        a.lsr_imm(true, 17, 16, 30);
        a.bfi(true, T1, 17, 6, 2);
        if kind != LOGIC {
            // OF (bit 11) from V (bit 28).
            a.lsr_imm(true, 17, 16, 28);
            a.bfi(true, T1, 17, 11, 1);
            if !keep_cf {
                a.ubfx(true, 17, 16, 29, 1);
                if matches!(kind, SUB | NZCV) {
                    let ok = a.eor_imm(false, 17, 17, 1);
                    debug_assert!(ok);
                }
                a.orr(true, T1, T1, 17);
            }
            if kind == NZCV {
                a.eor(true, 17, FS1, FRES);
            } else {
                a.eor(true, 17, FS1, FS2);
                a.eor(true, 17, 17, FRES);
            }
            a.lsr_imm(true, 17, 17, 4);
            a.bfi(true, T1, 17, 4, 1);
        }
        done_jumps.push(a.bcond_fwd(Cond::Al));
        let here = a.pos();
        a.fix_bcond(skip, here);
    };

    // Emit one shift arm (SHL/SHR/SAR, 32-bit or 64-bit) for `1 <= FS2 <= size*8`; falls back
    // to `helper` with T0/T1 untouched when `FS2 == 0 || FS2 > size*8`.
    let emit_shift = |a: &mut Asm,
                      kind: u64,
                      size: u8,
                      fallbacks: &mut Vec<usize>,
                      done_jumps: &mut Vec<usize>| {
        let op = (kind | (u64::from(size) << 8)) as u32;
        let sf = size == 8;
        let bits = u32::from(size) * 8;
        a.cmp_imm(true, FOP, op);
        let skip = a.bcond_fwd(Cond::Ne);
        // Unsigned range check: `FS2 - 1 <= bits - 1` iff `1 <= FS2 <= bits`.
        a.sub_imm(true, 11, FS2, 1);
        a.cmp_imm(true, 11, bits - 1);
        fallbacks.push(a.bcond_fwd(Cond::Hi));
        a.ldr_uoff(8, T1, ST, off::RFLAGS);
        a.mov_imm(true, 17, fl::ARITH);
        a.bic(true, T1, T1, 17);
        a.cmp_imm(sf, FRES, 0);
        a.mrs_nzcv(16);
        a.lsr_imm(true, 17, 16, 30);
        a.bfi(true, T1, 17, 6, 2);
        match kind {
            SHL => {
                a.movz(true, 11, bits, 0);
                a.sub(true, 11, 11, FS2);
                a.lsrv(sf, 12, FS1, 11);
                let ok = a.and_imm(false, 12, 12, 1);
                debug_assert!(ok);
                a.orr(true, T1, T1, 12);
                // OF = SF ^ CF
                a.lsr_imm(true, 17, 16, 31);
                a.eor(false, 17, 17, 12);
                a.bfi(true, T1, 17, 11, 1);
            }
            SHR => {
                // x11 already holds FS2 - 1.
                a.lsrv(sf, 12, FS1, 11);
                let ok = a.and_imm(false, 12, 12, 1);
                debug_assert!(ok);
                a.orr(true, T1, T1, 12);
                // OF = top bit of src1 (`a & sb != 0`)
                a.ubfx(true, 17, FS1, bits - 1, 1);
                a.bfi(true, T1, 17, 11, 1);
            }
            SAR => {
                // x11 already holds FS2 - 1; 32-bit ASRV sign-extends bit 31, 64-bit bit 63.
                a.asrv(sf, 12, FS1, 11);
                let ok = a.and_imm(false, 12, 12, 1);
                debug_assert!(ok);
                a.orr(true, T1, T1, 12);
                // OF = 0, AF = 0 (already cleared).
            }
            _ => unreachable!("shift kind"),
        }
        done_jumps.push(a.bcond_fwd(Cond::Al));
        let here = a.pos();
        a.fix_bcond(skip, here);
    };

    // Dispatch ordered by measured frequency: ADD32 (67%), DEC32 (23%), INC32 (5.5%), SHL32 (4%), then
    // remaining 32/64-bit common kinds.
    emit_arith(a, ADD, 4, &mut done_jumps);
    emit_arith(a, DEC, 4, &mut done_jumps);
    emit_arith(a, INC, 4, &mut done_jumps);
    emit_shift(a, SHL, 4, &mut fallbacks, &mut done_jumps);
    emit_arith(a, SUB, 4, &mut done_jumps);
    emit_arith(a, LOGIC, 4, &mut done_jumps);
    emit_arith(a, NZCV, 8, &mut done_jumps);
    emit_arith(a, ADD, 8, &mut done_jumps);
    emit_arith(a, SUB, 8, &mut done_jumps);
    emit_arith(a, LOGIC, 8, &mut done_jumps);
    emit_arith(a, INC, 8, &mut done_jumps);
    emit_arith(a, DEC, 8, &mut done_jumps);
    emit_shift(a, SHR, 4, &mut fallbacks, &mut done_jumps);
    emit_shift(a, SAR, 4, &mut fallbacks, &mut done_jumps);
    emit_shift(a, SHL, 8, &mut fallbacks, &mut done_jumps);
    emit_shift(a, SHR, 8, &mut fallbacks, &mut done_jumps);
    emit_shift(a, SAR, 8, &mut fallbacks, &mut done_jumps);

    // Unhandled kind/size/count or HELPER_PROFILE: tail-branch to `stubs.helper` with T0/T1 intact.
    let fb = a.pos();
    for p in fallbacks {
        a.fix_bcond(p, fb);
    }
    a.b(fb, helper);

    // Shared epilogue: pure-integer SWAR 8-bit even parity of FRES into w17, merge PF (bit 2),
    // store RFLAGS, set FOP = MATERIALIZED, T0 = 0, ret.
    let done = a.pos();
    for p in done_jumps {
        a.fix_bcond(p, done);
    }
    a.eor_lsr(false, 17, FRES, FRES, 4);
    let ok = a.and_imm(false, 17, 17, 0xf);
    debug_assert!(ok);
    a.movz(false, 16, 0x9669, 0);
    a.lsrv(false, 17, 16, 17);
    let ok = a.and_imm(false, 17, 17, 1);
    debug_assert!(ok);
    a.orr_lsl(true, T1, T1, 17, 2);
    a.str_uoff(8, T1, ST, off::RFLAGS);
    a.movz(true, FOP, MATERIALIZED as u32, 0);
    a.movz(true, T0, 0, 0);
    if scrub {
        scrub_for_mutants(a, &[T1, 11, 12, 16, 17]);
    }
    a.ret();

    entry
}

// ---- helpers called from generated code (through the helper stub) ----

/// Execute one instruction with the interpreter. Returns 0 or a fault code.
pub(crate) extern "C" fn helper_interp(st: *mut CpuState, h: *const HInst) -> u64 {
    // SAFETY: st is the running thread's state; h points into the Jit's arena (alive while
    // its block is); guest memory validity is the run() caller's contract.
    unsafe {
        let st = &mut *st;
        let h = &*h;
        st.rip = h.addr;
        if probe::is_marker(&h.inst) {
            // a VMMATE_X86_PROBE address: log, then its own translation runs
            probe::hit(st, h.addr);
            return 0;
        }
        if HELPER_PROFILE.load(std::sync::atomic::Ordering::Relaxed) {
            profile_site(h);
            if let decode::Op::X87(code) = h.inst.op
                && helper_why()
            {
                let why = translate::x87_slow_reason(st, &h.inst, code);
                profile_key(ProfKey::Text(format!("why:X87({code:#05x}) {why}")));
            }
        }
        // interp::exec moves rip past the instruction first: a host fault on guest memory in
        // here must report the instruction itself (fault::redirect_guest_fault)
        let slot = fault::helper_enter(st, h.addr);
        let r = match interp::exec(st, &h.inst) {
            Ok(()) => 0,
            Err(f) => fault_code(f),
        };
        let smc = fault::helper_leave(slot);
        if r == 0 && !smc && mxcsr_daz_alone(st.mxcsr) {
            // it left MXCSR with DAZ alone (LDMXCSR, FXRSTOR, XRSTOR): the rest runs in the
            // interpreter ([`fpcr_stub`], Jit::run)
            st.fault_addr = st.rip;
            return SMC_RESUME;
        }
        if r == 0
            && !smc
            && st.fpx != 0
            && (st.mxcsr & 0x1f80 != 0x1f80 || (st.x87_cw_sw >> 16) & !st.x87_cw_sw & 0x3f != 0)
            && crate::fpx::interp_now_on(st, hw_enables())
        {
            // it unmasked an exception class or left an x87 exception pending
            // (Config::fp_exceptions; the two bit tests before fpx's decision keep the usual
            // case, everything masked, to a few instructions): the rest runs in the
            // interpreter, which raises them
            st.fault_addr = st.rip;
            FP_MODE_EXITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return FP_MODE;
        }
        if r == 0 && matches!(h.inst.op, decode::Op::Clflush) && FLUSH_LINE.get() != 0 {
            // a flush of a line in a page whose writes no longer fault (a JIT's code heap
            // given up; interp::exec noted it): what the line held is dropped before the next
            // instruction runs
            st.fault_addr = st.rip;
            return SMC_FLUSH;
        }
        if smc && r == 0 {
            // it wrote to translated code, maybe the calling block's own: the block is left,
            // and the run loop goes on at the next instruction (`SMC_RESUME`)
            st.fault_addr = st.rip;
            SMC_RESUMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return SMC_RESUME;
        }
        r
    }
}

thread_local! {
    static BLOCK_TRACE: std::cell::RefCell<(usize, [u64; 64])> =
        const { std::cell::RefCell::new((0, [0; 64])) };
}

/// Helper called at the start of every block with `Config::trace_blocks`.
pub(crate) extern "C" fn helper_trace_block(_st: *mut CpuState, rip: u64) -> u64 {
    let hook = TRACE_HOOK.load(std::sync::atomic::Ordering::Relaxed);
    if hook != 0 {
        // SAFETY: set by a test with this signature.
        let f: extern "C" fn() = unsafe { std::mem::transmute(hook) };
        f();
    }
    BLOCK_TRACE.with(|t| {
        let mut t = t.borrow_mut();
        let k = t.0;
        t.1[k % 64] = rip;
        t.0 = k + 1;
    });
    0
}

/// The calling thread's last (up to 64) block entries, oldest first (`Config::trace_blocks`).
pub fn block_trace() -> Vec<u64> {
    BLOCK_TRACE.with(|t| {
        let t = t.borrow();
        let n = t.0.min(64);
        (0..n).map(|k| t.1[(t.0 - n + k) % 64]).collect()
    })
}

/// Count interpreter-helper executions per mnemonic ([`helper_profile`]).
pub static HELPER_PROFILE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Per key: executions, and how many of them had a memory operand.
type Counts = HashMap<String, (u64, u64)>;
static HELPER_COUNTS: std::sync::Mutex<Option<Counts>> = std::sync::Mutex::new(None);

/// `VMMATE_X86_HELPER_WHY=1` (with the helper profile): x87 instructions the helper runs
/// are also counted under `why:X87(code) <reason>`, the first condition that sent their fast
/// path to the helper (`translate::x87_slow_reason`). Diagnostics only: these keys double
/// count the helper's executions.
fn helper_why() -> bool {
    static WHY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WHY.get_or_init(|| std::env::var_os("VMMATE_X86_HELPER_WHY").is_some_and(|v| v == "1"))
}

/// A count of the flag helpers (and the x87 reasons) by what they were asked: named only when
/// read ([`ProfKey::name`]), so counting formats nothing.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ProfKey {
    Cond {
        cc: u64,
        op: u64,
    },
    Materialize {
        site: u64,
        op: u64,
    },
    /// site: the guest address tier 2 passes (0 from tier 1), kept only for a kind that is no
    /// record (a lazy-flags register that held something else; PH1D, plan xlat-2x 10.1)
    SaveCf {
        op: u64,
        site: u64,
    },
    Text(String),
}

impl ProfKey {
    fn name(&self) -> String {
        match self {
            ProfKey::Cond { cc, op } => {
                format!("cond cc={cc} kind={} size={}", op & 0xff, op >> 8)
            }
            ProfKey::Materialize { site, op } => format!(
                "materialize site={site} kind={} size={}",
                op & 0xff,
                op >> 8
            ),
            ProfKey::SaveCf { op, site: 0 } => {
                format!("save_cf kind={} size={}", op & 0xff, op >> 8)
            }
            ProfKey::SaveCf { op, site } => {
                format!("save_cf kind={} size={} site={site:#x}", op & 0xff, op >> 8)
            }
            ProfKey::Text(s) => s.clone(),
        }
    }
}

/// Count `key` in the thread's table (no shared lock: run 4 of x86-emulator.md 10.37 spent 6 %
/// of its stacks on the one process-wide mutex this took before).
fn profile_key(key: ProfKey) {
    let mut key = Some(key);
    let counted = SITES.try_with(|s| {
        let mut m = s.0.lock().unwrap_or_else(|e| e.into_inner());
        *m.keys.entry(key.take().expect("once")).or_default() += 1;
    });
    if counted.is_err()
        && let Some(k) = key
    {
        // (the thread's locals are gone: it is ending)
        fold_key(k.name(), 1, 0);
    }
}

/// One thread's helper counts by call site (the `HInst`'s address; its instruction kept to
/// name it later) and by [`ProfKey`]: no allocation and no shared lock on the helper's path.
/// Read by [`helper_profile_full`]; folded into [`HELPER_COUNTS`] when the thread ends.
type SiteCounts = HashMap<usize, (Inst, u64, u64)>;
#[derive(Default)]
struct ThreadTables {
    sites: SiteCounts,
    keys: HashMap<ProfKey, u64>,
}
type SiteMap = std::sync::Arc<std::sync::Mutex<ThreadTables>>;
static SITE_THREADS: std::sync::Mutex<Vec<SiteMap>> = std::sync::Mutex::new(Vec::new());

struct ThreadSites(SiteMap);

impl ThreadSites {
    fn new() -> Self {
        let m = SiteMap::default();
        SITE_THREADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(m.clone());
        ThreadSites(m)
    }
}

impl Drop for ThreadSites {
    fn drop(&mut self) {
        // The registry lock is held throughout, so a reader (which takes it first too) sees
        // these counts either in this thread's table or in the shared one, never in both or
        // neither. Lock order: SITE_THREADS, then a thread's table, then HELPER_COUNTS.
        let mut threads = SITE_THREADS.lock().unwrap_or_else(|e| e.into_inner());
        let t = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, (i, n, mem)) in t.sites {
            fold_key(profile_name(&i), n, mem);
        }
        for (k, n) in t.keys {
            fold_key(k.name(), n, 0);
        }
        threads.retain(|m| !std::sync::Arc::ptr_eq(m, &self.0));
    }
}

thread_local! {
    static SITES: ThreadSites = ThreadSites::new();
}

fn fold_key(key: String, n: u64, mem: u64) {
    let mut g = HELPER_COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let e = g.get_or_insert_with(HashMap::new).entry(key).or_default();
    e.0 += n;
    e.1 += mem;
}

/// Sites a thread's table holds at most: block churn frees `HInst`s and allocates new ones (each a
/// new site), so a full table's counts are folded into the shared table by name and it starts
/// again empty (emu-perf review: the tables grew without bound).
const SITE_CAP: usize = 4096;

/// A helper call from site `h` (per-thread counts, see [`SiteCounts`]).
fn profile_site(h: &HInst) {
    let site = h as *const HInst as usize;
    let mem = h
        .inst
        .ops
        .iter()
        .any(|o| matches!(o, decode::Operand::Mem(_))) as u64;
    let counted = SITES.try_with(|s| {
        let mut g = s.0.lock().unwrap_or_else(|e| e.into_inner());
        let m = &mut g.sites;
        let room = m.len() < SITE_CAP;
        match m.get_mut(&site) {
            Some(e) if e.0 == h.inst => {
                e.1 += 1;
                e.2 += mem;
                return;
            }
            None if room => {
                m.insert(site, (h.inst, 1, mem));
                return;
            }
            _ => {}
        }
        drop(g);
        // a site whose HInst was freed and its memory reused (or a single-step slot): the old
        // instruction's counts go to the shared table; a full table: all of them. Under the
        // registry lock (its order: SITE_THREADS, a thread's table, HELPER_COUNTS), so a
        // reader sees each count in one table or the other.
        let _threads = SITE_THREADS.lock().unwrap_or_else(|e| e.into_inner());
        let mut g = s.0.lock().unwrap_or_else(|e| e.into_inner());
        let m = &mut g.sites;
        if m.len() >= SITE_CAP {
            for (_, (i, n, k)) in m.drain() {
                fold_key(profile_name(&i), n, k);
            }
        } else if let Some(e) = m.get_mut(&site)
            && e.0 != h.inst
        {
            let (i, n, k) = std::mem::replace(e, (h.inst, 0, 0));
            fold_key(profile_name(&i), n, k);
        }
        let e = m.entry(site).or_insert((h.inst, 0, 0));
        e.1 += 1;
        e.2 += mem;
    });
    if counted.is_err() {
        // (the thread's locals are gone: it is ending)
        fold_key(profile_name(&h.inst), 1, mem);
    }
}

/// The profile's name of an instruction form (`V.`: a VEX form).
fn profile_name(i: &Inst) -> String {
    // (PCMPxSTRx: the imm8 too, whose aggregation decides which forms are translated)
    let imm = match (i.op, i.ops[2]) {
        (decode::Op::Pcmpstr(_), decode::Operand::Imm(v)) => format!(" imm={:#04x}", v as u8),
        _ => String::new(),
    };
    format!(
        "{}{:?}/{}{}{imm}",
        if i.vex != 0 { "V." } else { "" },
        i.op,
        i.size,
        if i.rep != decode::Rep::None {
            " rep"
        } else {
            ""
        }
    )
}

/// Helper executions per mnemonic, most frequent first (debugging the JIT's coverage).
pub fn helper_profile() -> Vec<(String, u64)> {
    helper_profile_full()
        .into_iter()
        .map(|(k, n, _)| (k, n))
        .collect()
}

/// [`helper_profile`] with each key's executions that had a memory operand.
pub fn helper_profile_full() -> Vec<(String, u64, u64)> {
    // (the registry lock first and held: a thread ending moves its counts under it)
    let threads = SITE_THREADS.lock().unwrap_or_else(|e| e.into_inner());
    let mut all: Counts = HELPER_COUNTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    let tables: Vec<(SiteCounts, HashMap<ProfKey, u64>)> = threads
        .iter()
        .map(|t| {
            let t = t.lock().unwrap_or_else(|e| e.into_inner());
            (t.sites.clone(), t.keys.clone())
        })
        .collect();
    drop(threads);
    for (m, keys) in tables {
        for (_, (i, n, mem)) in m {
            let e = all.entry(profile_name(&i)).or_default();
            e.0 += n;
            e.1 += mem;
        }
        for (k, n) in keys {
            all.entry(k.name()).or_default().0 += n;
        }
    }
    let mut v: Vec<(String, u64, u64)> = all.into_iter().map(|(k, v)| (k, v.0, v.1)).collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    v
}

/// `VMMATE_X86_HELPER_PROFILE=<ms>[,<every ms>]`: print the process's helper counts (top 16)
/// to stderr `after_ms` after start, then every `every_ms` (0: once), for apps that never end a
/// thread (thread exit prints them with `VMMATE_X86_STATS`).
/// The x87 run counters, process-wide (`VMMATE_X86_STATS` at thread exit and the periodic
/// helper report): double runs translated, entries skipped for preset MXCSR flags, rollbacks;
/// screened runs translated, skipped, rolled back, retried; 64-bit variants translated.
pub use translate::x87splits;

/// `Config::x87_splits`' report (the `top` heads; nothing when no block was recorded).
pub fn x87_splits_report(top: usize) -> Vec<String> {
    if !x87splits::any() {
        return Vec::new();
    }
    x87splits::report(top)
}

/// The VMMATE_X86_STATS line of the FP modes generated code cannot run:
/// instructions interpreted for DAZ alone or an unmasked exception ([`DAZ_STEPS`]), denormal-input
/// traps under FTZ alone in generated code and elsewhere, and trap storms throttled.
pub fn fp_stats_line() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "vmmate-x86: process: fp_interp_steps {} ftz traps {} host {} throttles {}",
        DAZ_STEPS.load(Relaxed),
        fault::FP_TRAPS.load(Relaxed),
        fault::FP_TRAPS_HOST.load(Relaxed),
        fault::FP_THROTTLES.load(Relaxed),
    )
}

pub fn x87_stats_line() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "vmmate-x86: process: x87 f64 runs {} skips {} rollbacks {} | screen runs {} skips {} rollbacks {} retries {} | pc64 runs {} | static runs {} stores {} forward deopts {} retries {} spills {} | short runs {} | g1 runs {} ints {} retries {} | neon jcc {} fnstsw {} retries {} side exits {} zone-free {} entries {}",
        X87_F64_RUNS.load(Relaxed),
        X87_F64_SKIPS.load(Relaxed),
        X87_F64_ROLLBACKS.load(Relaxed),
        X87_SCREEN_RUNS.load(Relaxed),
        X87_SCREEN_SKIPS.load(Relaxed),
        X87_SCREEN_ROLLBACKS.load(Relaxed),
        X87_SCREEN_RETRIES.load(Relaxed),
        X87_PC64_RUNS.load(Relaxed),
        X87_STATIC_RUNS.load(Relaxed),
        X87_STATIC_STORES.load(Relaxed),
        X87_STATIC_FORWARD_DEOPTS.load(Relaxed),
        X87_STATIC_RETRIES.load(Relaxed),
        X87_STATIC_SPILLS.load(Relaxed),
        X87_SHORT_RUNS.load(Relaxed),
        X87_G1_RUNS.load(Relaxed),
        X87_G1_INTS.load(Relaxed),
        X87_G1_RETRIES.load(Relaxed),
        X87_NEON_JCC.load(Relaxed),
        X87_NEON_FNSTSW.load(Relaxed),
        X87_NEON_RETRIES.load(Relaxed),
        X87_NEON_SIDE_EXITS.load(Relaxed),
        X87_NEON_ZONE_RUNS.load(Relaxed),
        X87_NEON_ZONE_ENTRIES.load(Relaxed),
    )
}

pub fn start_helper_report(after_ms: u64, every_ms: u64) {
    let _ = std::thread::Builder::new()
        .name("vmmate-helperprof".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(after_ms));
            loop {
                let v = helper_profile();
                let total: u64 = v.iter().map(|e| e.1).sum();
                eprintln!("vmmate-x86: helper profile: {total} helper calls");
                eprintln!("{}", x87_stats_line());
                for (k, n) in v.iter().take(16) {
                    eprintln!("vmmate-x86: helper {k}: {n}");
                }
                if every_ms == 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(every_ms));
            }
        });
}

/// Evaluate condition code `cc` from the lazy flags.
pub(crate) extern "C" fn helper_cond(st: *mut CpuState, cc: u64) -> u64 {
    if HELPER_PROFILE.load(std::sync::atomic::Ordering::Relaxed) {
        // SAFETY: as below.
        let op = unsafe { (*st).flags.op };
        profile_key(ProfKey::Cond { cc, op });
    }
    // SAFETY: st is the running thread's state.
    unsafe { (*st).flags.cond(cc as u8) as u64 }
}

/// Materialize every flag into `rflags` (before an instruction that sets only some of them).
pub(crate) extern "C" fn helper_materialize(st: *mut CpuState, site: u64) -> u64 {
    if HELPER_PROFILE.load(std::sync::atomic::Ordering::Relaxed) {
        // SAFETY: as below.
        let op = unsafe { (*st).flags.op };
        profile_key(ProfKey::Materialize { site, op });
    }
    // SAFETY: st is the running thread's state.
    unsafe {
        let f = &mut (*st).flags;
        let r = f.rflags();
        f.set_rflags(r);
    }
    0
}

/// Calls of [`helper_save_cf`] from a tier-2 region's entry, by the lazy-flags kind (tests).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static T2_SAVE_CF: [std::sync::atomic::AtomicU64; 16] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// Materialize CF into `rflags` (before INC/DEC, which preserve it). `site`: the guest
/// address of a tier-2 region's entry INC/DEC (0 from tier 1), for the profile key.
pub(crate) extern "C" fn helper_save_cf(st: *mut CpuState, site: u64) -> u64 {
    #[cfg(feature = "test-hooks")]
    if site != 0 {
        // SAFETY: as below.
        let kind = unsafe { (*st).flags.op } & 0xff;
        if let Some(n) = T2_SAVE_CF.get(kind as usize) {
            n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    if HELPER_PROFILE.load(std::sync::atomic::Ordering::Relaxed) {
        // SAFETY: as below.
        let op = unsafe { (*st).flags.op };
        let site = if op & 0xff > SBB && op != crate::flags::NZCV_OP {
            site
        } else {
            0
        };
        profile_key(ProfKey::SaveCf { op, site });
    }
    // SAFETY: st is the running thread's state.
    unsafe {
        let f = &mut (*st).flags;
        let cf = f.cf() as u64;
        f.rflags = (f.rflags & !crate::state::fl::CF) | cf;
    }
    0
}

/// Kind constant for the lazy-flags register (kind | size << 8).
pub(crate) fn flag_op(kind: u64, size: u8) -> u64 {
    kind | (size as u64) << 8
}

pub(crate) use flags::{
    ADC, ADD, DEC, INC, LOGIC, MATERIALIZED, NZCV, NZCV_OP, SAR, SBB, SHL, SHR, SUB,
};

/// Plain flushes of (NULL, 0) ([`flush_request`], counted where the request is recognised,
/// with or without a translator; `VMMATE_X86_STATS`).
pub static NULL_FLUSHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Blocks those flushes dropped ([`Jit::invalidate_flush`]).
pub static NULL_FLUSH_BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The most blocks one of them dropped.
pub static NULL_FLUSH_MAX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Requests of (NULL, 0) that are not `FlushInstructionCache`: notifications whose range came
/// out empty at address 0 (an unmap of a free address, `ReadFile(h, NULL, 0)`); they drop
/// nothing ([`flush_request`]).
pub static NULL_NOTIFIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The size word of `FlushInstructionCache(process, NULL, 0)` as the PE sides send it
/// (`XT_FLUSH_ALL`, pe/xtajit_abi.h): the largest plain size, which no notification of a real
/// range reaches. A notification shares the PE sides' `flush()` with the API and can come out
/// as (NULL, 0) itself, so (NULL, 0) cannot be the request for the whole process.
pub const FLUSH_ALL: u64 = !(1 << 63);

/// The range an instruction-cache flush request names, for [`Jit::invalidate_flush`]: the base
/// and size of `NtFlushInstructionCache` as the PE side hands them on. `FlushInstructionCache`
/// of (NULL, 0) is the whole process on Windows (CoreCLR's when a collectible assembly
/// unloads); the PE sides send it as (0, [`FLUSH_ALL`]), given here as `(0, u64::MAX)`, the
/// range every translation is dropped for; it dropped nothing before. Any other
/// request is its own range: (NULL, 0) is a notification's empty range (counted), and a
/// non-null base with size 0 names no byte. Not for commits and resets, whose size word carries
/// a marker (`XT_FLUSH_IF_CODE`): the host tells those apart first.
pub fn flush_request(addr: u64, size: u64) -> (u64, u64) {
    match (addr, size) {
        (0, FLUSH_ALL) => {
            NULL_FLUSHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (0, u64::MAX)
        }
        (0, 0) => {
            NULL_NOTIFIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (0, 0)
        }
        _ => (addr, size),
    }
}

#[cfg(test)]
mod thread_block_tests {
    use std::sync::atomic::Ordering;

    /// A ready thread's block is freed at its exit, by READY_KEY's destructor, which finds the
    /// key's value already null (REV-xo1 LOW 3: no handler can see a freed block).
    #[test]
    fn thread_block_is_freed_at_thread_exit() {
        let before = super::BLOCKS_FREED.load(Ordering::SeqCst);
        std::thread::spawn(|| {
            assert!(!super::signals_ready());
            let d = super::DeferSignals::new();
            assert!(super::signals_ready() && super::holds_lock_signal());
            assert!(super::defer_signal(libc::SIGUSR1));
            // (the deferred signal would be raised by the last unlock: take it back first)
            super::block().expect("block").deferred.set(0);
            drop(d);
            assert!(!super::holds_lock_signal() && !super::defer_signal(libc::SIGUSR1));
            super::set_host_thread(0x1234);
            assert_eq!(super::host_thread(), 0x1234);
        })
        .join()
        .expect("thread");
        assert!(super::BLOCKS_FREED.load(Ordering::SeqCst) > before);
        assert_eq!(super::BLOCK_DTOR_SAW_VALUE.load(Ordering::SeqCst), 0);
    }

    /// A thread-exit destructor that locks after READY_KEY's destructor freed the thread's block
    /// (a pthread key made after READY_KEY: libpthread runs a pass's keys in ascending order;
    /// dyld's thread-local destructors run earlier, under its own older key) gets no new block
    /// and defers nothing: no panic, no block made again, and a signal arriving there would run
    /// at once (REV flk2-xo1-foreign MEDIUM 2).
    #[test]
    fn a_lock_after_the_block_was_freed_defers_nothing() {
        static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        extern "C" fn late(_: *mut libc::c_void) {
            let gone = !super::signals_ready();
            let d = super::DeferSignals::new();
            let none = !super::signals_ready()
                && !super::holds_lock_signal()
                && !super::defer_signal(libc::SIGUSR1);
            drop(d);
            let still = !super::signals_ready();
            SEEN.store(
                1 | u32::from(gone) << 1 | u32::from(none) << 2 | u32::from(still) << 3,
                Ordering::SeqCst,
            );
        }
        // READY_KEY first (this thread made ready), then the later key
        drop(super::DeferSignals::new());
        let mut key: libc::pthread_key_t = 0;
        // SAFETY: a new key, never deleted (a test process).
        assert_eq!(unsafe { libc::pthread_key_create(&mut key, Some(late)) }, 0);
        assert!(key as usize + 1 > super::READY_KEY.load(Ordering::SeqCst));
        std::thread::spawn(move || {
            drop(super::DeferSignals::new());
            assert!(super::signals_ready());
            // SAFETY: our key; any non-null value makes its destructor run at exit.
            let set = unsafe { libc::pthread_setspecific(key, std::ptr::dangling()) };
            assert_eq!(set, 0);
        })
        .join()
        .expect("thread");
        // ran, saw the block gone, deferred nothing under the lock, made no block again
        assert_eq!(SEEN.load(Ordering::SeqCst), 0b1111);
    }

    /// A `SignalGuard` entered on a thread without a `ThreadBlock` still keeps
    /// `in_signal_handler()` true when `lock_enter` readies a `ThreadBlock` inside its scope
    /// (foreign thread SMC fault under `VMMATE_X86_SMC_FOREIGN=0`), and
    /// nested guards on both unready and ready paths unwind back to false.
    #[test]
    fn signal_guard_on_unready_thread_survives_ready_block() {
        std::thread::spawn(|| {
            assert!(!super::signals_ready());
            assert!(!super::in_signal_handler());
            let outer = super::SignalGuard::enter();
            assert!(!super::signals_ready());
            assert!(super::in_signal_handler());
            // lock_enter readies a ThreadBlock with in_handler == 0 mid-handler
            let lock = super::DeferSignals::new();
            assert!(super::signals_ready());
            assert!(super::in_signal_handler());
            // nested guard now uses ThreadBlock::in_handler; dropping it leaves outer active
            let inner = super::SignalGuard::enter();
            assert!(super::in_signal_handler());
            drop(inner);
            assert!(super::in_signal_handler());
            drop(lock);
            drop(outer);
            assert!(!super::in_signal_handler());
            // ready-thread AtomicU32 nesting
            let a = super::SignalGuard::enter();
            let b = super::SignalGuard::enter();
            assert!(super::in_signal_handler());
            drop(b);
            assert!(super::in_signal_handler());
            drop(a);
            assert!(!super::in_signal_handler());
        })
        .join()
        .expect("thread");
    }
}

#[cfg(test)]
mod ring_tests {
    /// [`super::ring_empty`] leaves every entry empty: key 0, host the indirect stub (plain
    /// stores and one barrier, no per-entry DMB).
    #[test]
    fn ring_empty_fills_every_entry() {
        let layout =
            std::alloc::Layout::from_size_align(super::data::RING_SIZE, super::data::RING_SIZE)
                .unwrap();
        // SAFETY: a fresh allocation of the ring's size and alignment, freed below.
        unsafe {
            let ring = std::alloc::alloc(layout);
            std::ptr::write_bytes(ring, 0xa5, super::data::RING_SIZE);
            super::ring_empty(ring as usize, 0x1234_5670);
            let e = std::slice::from_raw_parts(ring as *const u64, super::data::RING_SIZE / 8);
            assert!(e.chunks(2).all(|p| p == [0, 0x1234_5670]));
            std::alloc::dealloc(ring, layout);
        }
    }
}

#[cfg(test)]
mod table_race {
    #[repr(C, align(16))]
    struct Entry([u64; 2]);

    fn ldp(p: *const u64) -> (u64, u64) {
        let (k, h): (u64, u64);
        // SAFETY: a 16-byte aligned entry of the test.
        unsafe {
            std::arch::asm!(
                "ldp {k}, {h}, [{p}]",
                k = out(reg) k,
                h = out(reg) h,
                p = in(reg) p,
                options(nostack, preserves_flags, readonly)
            )
        };
        (k, h)
    }

    /// The dispatcher's insert and the indirect stub's lock-free STP into one slot: a reader
    /// sees only whole pairs (emu-9: the three-store insert let `(key, ec_call)` mix).
    #[test]
    fn insert_and_stub_store_never_mix_pairs() {
        const G: u64 = 0x1_4011_4776; // a block (dispatcher insert)
        const H: u64 = 0x7000_1000;
        const E: u64 = 0x6fff_f5f8_2570; // an ARM64EC target (stub insert)
        const X: u64 = 0x7000_0040; // ec_call
        let p = Box::into_raw(Box::new(Entry([0, 0]))) as usize;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let run = |f: fn(usize)| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    f(p)
                }
            })
        };
        // SAFETY: the test's aligned entry.
        let a = run(|p| unsafe { super::table_store(p as *mut u64, G, H) });
        let b = run(|p| {
            // SAFETY: as above (the indirect stub's STP).
            unsafe {
                std::arch::asm!(
                    "stp {g}, {h}, [{p}]",
                    g = in(reg) E,
                    h = in(reg) X,
                    p = in(reg) p,
                    options(nostack, preserves_flags)
                )
            }
        });
        // (both writers seen often: they really raced; at most 2 s)
        let (mut bad, mut gh, mut ex) = (0u64, 0u64, 0u64);
        let t0 = std::time::Instant::now();
        while (gh < 100_000 || ex < 100_000 || t0.elapsed().as_millis() < 300)
            && t0.elapsed().as_secs() < 2
        {
            match ldp(p as *const u64) {
                (G, H) => gh += 1,
                (E, X) => ex += 1,
                (0, 0) => {}
                _ => bad += 1,
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        a.join().unwrap();
        b.join().unwrap();
        // SAFETY: from Box::into_raw above; the threads are gone.
        drop(unsafe { Box::from_raw(p as *mut Entry) });
        assert!(gh > 0 && ex > 0, "no race: {gh} {ex}");
        assert_eq!(bad, 0, "mixed pairs ({gh} {ex})");
    }

    /// The Rust reader of the lock-free re-entry path (`table_lookup`) against a slot going
    /// `(G, H1)` → `(E, ec_call)` → `(G, H2)`: it returns H1, H2 or nothing, never ec_call
    /// (emu-9b: its two loads of the key around the host read `(G, ec_call)`).
    #[test]
    fn rust_reader_never_mixes_pairs() {
        const G: u64 = 0x1_4011_4776;
        const H1: u64 = 0x7000_1000;
        const H2: u64 = 0x7000_2000;
        const E: u64 = G ^ (1 << 40); // another key, the same slot
        const X: u64 = 0x7000_0040; // ec_call
        assert_eq!(super::table_hash(E), super::table_hash(G));
        // a data area: 16-byte aligned (u128), table at data::TABLE
        let area = vec![0u128; super::data::SIZE / 16].into_boxed_slice();
        let data = Box::into_raw(area) as *mut u128 as usize;
        let slot = data + super::data::TABLE as usize + super::table_hash(G) * 16;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let p = slot as *mut u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // SAFETY: the test's aligned entry (dispatcher, stub, dispatcher).
                    unsafe {
                        super::table_store(p, G, H1);
                        std::arch::asm!(
                            "stp {g}, {h}, [{p}]",
                            g = in(reg) E,
                            h = in(reg) X,
                            p = in(reg) p,
                            options(nostack, preserves_flags)
                        );
                        super::table_store(p, G, H2);
                        std::arch::asm!(
                            "stp {g}, {h}, [{p}]",
                            g = in(reg) E,
                            h = in(reg) X,
                            p = in(reg) p,
                            options(nostack, preserves_flags)
                        );
                    }
                }
            })
        };
        let (mut bad, mut hit, mut miss) = (0u64, 0u64, 0u64);
        let t0 = std::time::Instant::now();
        while (hit < 100_000 || miss < 100_000 || t0.elapsed().as_millis() < 300)
            && t0.elapsed().as_secs() < 2
        {
            match super::table_lookup(data as *mut u8, G) {
                Some(h) if h as u64 == H1 || h as u64 == H2 => hit += 1,
                None => miss += 1,
                Some(_) => bad += 1,
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        w.join().unwrap();
        // SAFETY: from Box::into_raw above; the writer is gone.
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                data as *mut u128,
                super::data::SIZE / 16,
            ))
        });
        assert!(hit > 0 && miss > 0, "no race: {hit} {miss}");
        assert_eq!(bad, 0, "(G, ec_call) read ({hit} {miss})");
    }

    /// OCTANE-JIT 2.1: two targets in one slot of a 16-bit table (their hashes
    /// differ in bit 16 only) keep an entry each in the 18-bit one, every hash stays inside the
    /// table, and the generated code's mask is an AND immediate.
    #[test]
    fn the_table_keeps_targets_a_16_bit_one_conflicted() {
        use super::{data, table_hash, table_lookup, table_store};
        assert_eq!(
            data::TABLE as usize + (16 << data::TABLE_BITS),
            272 + (16 << 18)
        );
        assert!(super::a64::Asm::new().and_imm(true, 17, 17, (1 << data::TABLE_BITS) - 1));
        let (a, b) = (0x7ff6_1234_5670u64, 0x7ff6_1234_5670u64 ^ (1 << 28));
        let h16 = |g: u64| (g ^ (g >> 12)) & 0xffff;
        assert_eq!(h16(a), h16(b), "one slot at 16 bits");
        assert_ne!(table_hash(a), table_hash(b), "two slots at 18 bits");
        let mut far = 0;
        for g in (0..1u64 << 22).map(|k| 0x1_4000_0000 + 7 * k) {
            assert!(table_hash(g) < 1 << data::TABLE_BITS);
            far = far.max(table_hash(g));
        }
        assert_eq!(far, (1 << data::TABLE_BITS) - 1, "the last slot is reached");
        let area = vec![0u128; data::SIZE / 16].into_boxed_slice();
        let d = Box::into_raw(area) as *mut u128 as *mut u8;
        for (g, h) in [(a, 0x1_0000u64), (b, 0x2_0000)] {
            // SAFETY: g's entry of the test's table.
            unsafe {
                table_store(
                    d.add(data::TABLE as usize + table_hash(g) * 16) as *mut u64,
                    g,
                    h,
                )
            };
        }
        assert_eq!(table_lookup(d, a), Some(0x1_0000));
        assert_eq!(table_lookup(d, b), Some(0x2_0000));
        assert_eq!(table_lookup(d, a ^ (1 << 16)), None);
        // SAFETY: from Box::into_raw above.
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                d as *mut u128,
                data::SIZE / 16,
            ))
        });
    }

    /// Every fault survives the helper's return code (`fault_code`, `fault_from`): an
    /// unmapped code becomes #GP there, silently. A new variant fails to compile here until
    /// it is listed.
    #[test]
    fn fault_codes_round_trip() {
        use super::{
            FP_MODE, FP_STEP, IC_DEOPT, SMC_FLUSH, SMC_STALE, T2F_ASK, T2F_RESUME, fault_code,
            fault_from,
        };
        use crate::Fault;
        let all = [
            Fault::InvalidOpcode,
            Fault::DivideError,
            Fault::Breakpoint,
            Fault::SoftInt(0),
            Fault::SoftInt(0x2d),
            Fault::SoftInt(0xff),
            Fault::GeneralProtection,
            Fault::Syscall,
            Fault::PageFault,
            Fault::SingleStep,
            Fault::Overflow,
            Fault::BoundRange,
            Fault::SimdFp,
            Fault::X87Fp,
        ];
        let mut codes = std::collections::HashSet::new();
        for f in all {
            match f {
                Fault::InvalidOpcode
                | Fault::DivideError
                | Fault::Breakpoint
                | Fault::SoftInt(_)
                | Fault::GeneralProtection
                | Fault::Syscall
                | Fault::PageFault
                | Fault::SingleStep
                | Fault::Overflow
                | Fault::BoundRange
                | Fault::SimdFp
                | Fault::X87Fp => {}
            }
            let code = fault_code(f);
            assert_eq!(fault_from(code), f, "code {code:#x}");
            assert!(codes.insert(code), "code {code:#x} twice");
            assert!(
                code != 0
                    && code
                        < FP_STEP
                            .min(SMC_FLUSH)
                            .min(SMC_STALE)
                            .min(FP_MODE)
                            .min(T2F_ASK)
                            .min(T2F_RESUME)
                            .min(IC_DEOPT),
                "code {code:#x}"
            );
        }
    }

    /// `Config::native_fpcr`'s cost in the stubs, as its doc states it: 5 instructions in
    /// fpcr_stub (3 run at the default MXCSR: TBZ, LSR, STR), 2 in the helper stub, 5 on the
    /// path every inline native return takes, and the fold out of line (26, run only when
    /// the callee changed FPCR's bits 8..24 or the hooked setter said so, the stale word's TBNZ
    /// among them); the stubs' size is rounded up to 16 bytes, so the difference of two sizes
    /// is the exact cost less up to 12 bytes or more up to 16 (the size without it ends 8 bytes
    /// past a 16-byte boundary since ECFL's inline_ret store: 144 of 152).
    /// Without `inline_ec` it adds nothing. Measured with `fp_exceptions` off, whose fold
    /// it shares ([`fp_exceptions_stub_cost`]).
    #[test]
    fn native_fpcr_stub_cost() {
        let size = |native_fpcr| {
            super::Jit::new(super::Config {
                inline_ec: true,
                native_fpcr,
                fp_exceptions: crate::fpx::Switch::Off,
                ..super::Config::default()
            })
            .stub_bytes
        };
        let (added, exact) = (size(true) - size(false), 4 * (5 + 2 + 5 + 26));
        assert!((exact - 12..exact + 16).contains(&added), "{added}");
        let plain = |native_fpcr| {
            super::Jit::new(super::Config {
                native_fpcr,
                ..super::Config::default()
            })
            .stub_bytes
        };
        assert_eq!(plain(true), plain(false));
    }

    /// `Config::fp_exceptions`' cost in the stubs with `inline_ec` and `native_fpcr` off,
    /// as its doc states it: 2 instructions in fpcr_stub (LSR, STR: the
    /// word), 5 on the path every inline native return takes, and the rebuild out of line (14,
    /// run only when the compare fires: MOV, LDR, MOV, BL, MOV, the unmasked test's 3, the DAZ
    /// alone test's 2 and the 4 of the exit and the way back). Without `inline_ec` it adds
    /// nothing; with native_fpcr on it adds the unmasked test's 3 to native_fpcr's fold.
    #[test]
    fn fp_exceptions_stub_cost() {
        let size = |inline_ec, native_fpcr, fp_exceptions| {
            super::Jit::new(super::Config {
                inline_ec,
                native_fpcr,
                fp_exceptions,
                ..super::Config::default()
            })
            .stub_bytes
        };
        let (off, on) = (crate::fpx::Switch::Off, crate::fpx::Switch::Interp);
        let added = size(true, false, on) - size(true, false, off);
        assert!((4 * 21 - 12..4 * 21 + 16).contains(&added), "{added}");
        assert_eq!(size(false, false, on), size(false, false, off));
        let added = size(true, true, on) - size(true, true, off);
        assert!((4 * 3 - 12..4 * 3 + 16).contains(&added), "{added}");
    }

    /// FEAT_FP16, which `Config::native_fpcr` requires: both of Linux's half-precision HWCAP
    /// bits (FPHP 9, ASIMDHP 10) say it, and this host (the CPU the tests run on) has it, so
    /// a Jit with the switch on starts.
    #[cfg(target_os = "linux")]
    #[test]
    fn native_fpcr_needs_fp16() {
        assert!(super::hwcap_fp16(1 << 9 | 1 << 10 | 1 << 8));
        assert!(!super::hwcap_fp16(1 << 9));
        assert!(!super::hwcap_fp16(1 << 10));
        assert!(!super::hwcap_fp16(!(1 << 9 | 1 << 10)));
        assert!(super::host_fp16());
        let _ = super::Jit::new(super::Config {
            native_fpcr: true,
            ..super::Config::default()
        });
    }

    /// Emptied slots never match a null target: slot 0's empty key is 1, and a removed entry
    /// loses its host with its key (a key-only clear left `(0, dropped block)`).
    #[test]
    fn empty_slots_miss_null() {
        let mut j = super::Jit::new(super::Config::default());
        let t = j.data as usize + super::data::TABLE as usize;
        // SAFETY: entry 0 of the Jit's table.
        assert_eq!(unsafe { super::table_read(t as *const u64) }, (1, 0));
        // a guest address of slot 0, inserted then removed
        let g = 0x10_0000_0000u64;
        assert_eq!(super::table_hash(g), 0);
        j.table_insert(g, 0x1234);
        // SAFETY: as above.
        assert_eq!(unsafe { super::table_read(t as *const u64) }, (g, 0x1234));
        j.table_remove(g);
        // SAFETY: as above.
        assert_eq!(unsafe { super::table_read(t as *const u64) }, (1, 0));
        assert_eq!(super::table_lookup(j.data, 0), None);
        j.table_insert(g, 0x1234);
        j.flush();
        // SAFETY: as above.
        assert_eq!(unsafe { super::table_read(t as *const u64) }, (1, 0));
    }

    /// An unmapped range of ARM64EC code: the entry a racing indirect call put back after the
    /// first scan (the bitmap still marked the page) goes once the bitmap is cleared, at the
    /// next invalidation or lookup.
    #[test]
    fn ec_entries_rescanned_after_bitmap_clears() {
        let mut j = super::Jit::new(super::Config::default());
        let e = 0x1000_3000u64; // ARM64EC code (byte 0x2000 of the bitmap, bit 3)
        let mut map = vec![0u8; 0x10000];
        map[(e >> 15) as usize] |= 1 << ((e >> 12) & 7);
        j.set_ec_bitmap(map.as_ptr() as u64);
        let p = j.table_slot(e);
        let stub = |p: *mut u64| {
            // SAFETY: the Jit's aligned entry (the stub's ARM64EC insert).
            unsafe {
                std::arch::asm!(
                    "stp {g}, {h}, [{p}]",
                    g = in(reg) e,
                    h = in(reg) 0x7000_0040u64,
                    p = in(reg) p,
                    options(nostack, preserves_flags)
                )
            }
        };
        stub(p);
        j.invalidate(e & !0xfff, 0x1000);
        // SAFETY: the Jit's entry.
        assert_eq!(unsafe { super::table_read(p) }.0, 0, "first scan");
        // the race: put back while the page is still marked
        stub(p);
        j.invalidate(0x5000_0000, 0x1000); // (unrelated: the bitmap still marks e)
        // SAFETY: as above.
        assert_eq!(unsafe { super::table_read(p) }.0, e, "kept while marked");
        assert_eq!(j.ec_pending.len(), 1);
        // Wine clears the bitmap after the unmap
        map[(e >> 15) as usize] = 0;
        j.invalidate(0x5000_0000, 0x1000);
        // SAFETY: as above.
        assert_eq!(unsafe { super::table_read(p) }, (0, 0), "rescan");
        assert!(j.ec_pending.is_empty());
        j.set_ec_bitmap(0);
    }
}

/// An x64 tail jump into an ARM64EC function whose x64 return address is an ARM64EC
/// continuation (no entry thunk): for example a C++ unwind funclet's `jmp operator delete`
/// reached through an exit thunk (launchers lane, 2026-11-05). The entry thunk's frame
/// overwrites [RSP-8], the slot ec_call popped the return address from; with
/// `Config::ec_ret_slot` resume writes it back, ec_call's RET check passes and the
/// continuation runs. Without it the run never returns (an endless loop).
/// Each case runs in a child process (this binary again), killed after a deadline.
#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
mod ec_tail_jump {
    use crate::CpuState;

    static HOST_SP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    std::arch::global_asm!(
        ".text",
        ".p2align 2",
        ".globl _vmm_ect_call",
        "_vmm_ect_call:",
        "stp x29, x30, [sp, #-16]!",
        "stp x27, x28, [sp, #-16]!",
        "stp x25, x26, [sp, #-16]!",
        "stp x23, x24, [sp, #-16]!",
        "stp x21, x22, [sp, #-16]!",
        "stp x19, x20, [sp, #-16]!",
        "stp d14, d15, [sp, #-16]!",
        "stp d12, d13, [sp, #-16]!",
        "stp d10, d11, [sp, #-16]!",
        "stp d8, d9, [sp, #-16]!",
        "adrp x9, {sp}@PAGE",
        "add x9, x9, {sp}@PAGEOFF",
        "mov x10, sp",
        "str x10, [x9]",
        "mov x16, x0",
        "mov x0, x1",
        "blr x16",
        "b 2f",
        ".p2align 2",
        ".word 0",
        ".globl _vmm_ect_cont",
        "_vmm_ect_cont:",
        "adrp x9, {sp}@PAGE",
        "add x9, x9, {sp}@PAGEOFF",
        "ldr x10, [x9]",
        "mov sp, x10",
        "mov x0, #1",
        "2:",
        "ldp d8, d9, [sp], #16",
        "ldp d10, d11, [sp], #16",
        "ldp d12, d13, [sp], #16",
        "ldp d14, d15, [sp], #16",
        "ldp x19, x20, [sp], #16",
        "ldp x21, x22, [sp], #16",
        "ldp x23, x24, [sp], #16",
        "ldp x25, x26, [sp], #16",
        "ldp x27, x28, [sp], #16",
        "ldp x29, x30, [sp], #16",
        "ret",
        ".p2align 4",
        "Lvmm_ect_thunk:",
        "sub sp, sp, #32",
        "stp x29, x30, [sp]",
        "str x9, [sp, #24]",
        "blr x9",
        "ldp x29, x30, [sp]",
        "add sp, sp, #32",
        "ldr x16, [x28, #{resume}]",
        "br x16",
        ".p2align 4",
        ".word 0, 0, 0",
        ".word (Lvmm_ect_thunk - Lvmm_ect_f) + 1",
        ".globl _vmm_ect_f",
        "_vmm_ect_f:",
        "Lvmm_ect_f:",
        "ret",
        sp = sym HOST_SP,
        resume = const std::mem::offset_of!(CpuState, resume),
    );

    unsafe extern "C" {
        fn vmm_ect_call(f: unsafe extern "C" fn(*mut u8) -> u64, arg: *mut u8) -> u64;
        fn vmm_ect_cont();
        fn vmm_ect_f();
    }

    unsafe extern "C" fn run_it(arg: *mut u8) -> u64 {
        // SAFETY: the pair child() passes, alive for the call.
        let (th, cpu) = unsafe { &mut *(arg as *mut (super::JitThread, CpuState)) };
        // SAFETY: the guest code and stack are child()'s mappings.
        let e = unsafe { th.run(cpu) };
        eprintln!("ec_tail_jump: the run returned {e:?}");
        0
    }

    const CHILD: &str = "VMMATE_TEST_EC_TAIL_JUMP_CHILD";

    /// Clears this task's EXC_CRASH and EXC_CORPSE_NOTIFY ports (the mask VMMate's hostcrash
    /// handler registers), so a child that faults (an expected outcome without the slot) still
    /// ends by its signal but nobody files a crash report for it (as vmmate-nt's shmobj tests).
    fn quiet_crash_ports() {
        // Under scripts/nocrash.sh the inherited ports are vmmate's crash handler, which files no
        // report; null ports hand the crash to ReportCrash (macOS 27: a forked
        // null-port child got an .ips bare and under nocrash.sh, one keeping nocrash's ports none).
        if std::env::var_os("VMMATE_NOCRASH_ACTIVE").is_some() {
            return;
        }
        const EXC_MASK_CRASH: u32 = 1 << 10;
        const EXC_MASK_CORPSE_NOTIFY: u32 = 1 << 13;
        const EXCEPTION_DEFAULT: i32 = 1;
        const THREAD_STATE_NONE: i32 = 5; // mach/arm/thread_status.h
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn task_set_exception_ports(
                task: u32,
                mask: u32,
                port: u32,
                behavior: i32,
                flavor: i32,
            ) -> i32;
        }
        // SAFETY: a Mach call on our own task; MACH_PORT_NULL (0) clears the ports of the mask.
        let r = unsafe {
            task_set_exception_ports(
                mach_task_self_,
                EXC_MASK_CRASH | EXC_MASK_CORPSE_NOTIFY,
                0,
                EXCEPTION_DEFAULT,
                THREAD_STATE_NONE,
            )
        };
        assert_eq!(r, 0, "task_set_exception_ports");
    }

    fn child(ret_slot: bool) {
        quiet_crash_ports();
        let (cont, f) = (
            vmm_ect_cont as *const () as u64,
            vmm_ect_f as *const () as u64,
        );
        let mut map = vec![0u8; (1usize << 47) >> 15];
        for a in [cont, f] {
            map[(a >> 15) as usize] |= 1 << ((a >> 12) & 7);
        }
        let j = super::SharedJit::new(super::Config {
            inline_ec: true,
            ec_ret_slot: ret_slot,
            ..super::Config::default()
        });
        j.lock().set_ec_bitmap(map.as_ptr() as u64);
        // movabs rax, cont; push rax; movabs rax, f; jmp rax
        let mut code = vec![0x48u8, 0xb8];
        code.extend_from_slice(&cont.to_le_bytes());
        code.extend_from_slice(&[0x50, 0x48, 0xb8]);
        code.extend_from_slice(&f.to_le_bytes());
        code.extend_from_slice(&[0xff, 0xe0]);
        let stack = vec![0u64; 4096];
        let mut cpu = CpuState::new();
        cpu.rip = code.as_ptr() as u64;
        cpu.gpr[4] = (stack.as_ptr() as u64 + 8 * 4096 - 64) & !15;
        let mut pair = Box::new((super::JitThread::new(j), cpu));
        // SAFETY: run_it gets the pair; the continuation comes back through vmm_ect_call's
        // saved frame with every callee-saved register restored.
        let r = unsafe { vmm_ect_call(run_it, &mut *pair as *mut _ as *mut u8) };
        println!("EC-TAIL-JUMP {r}");
        // the run's host frames were abandoned (continuation style): nothing is torn down
        std::mem::forget(pair);
        std::mem::forget(stack);
        std::mem::forget(code);
        std::mem::forget(map);
    }

    fn parent(name: &str, ret_slot: bool, secs: u64) -> Option<String> {
        let mut c = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, if ret_slot { "1" } else { "0" })
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("child");
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(secs) {
            if c.try_wait().expect("wait").is_some() {
                let mut s = String::new();
                std::io::Read::read_to_string(c.stdout.as_mut().expect("stdout"), &mut s).ok();
                return Some(s);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        c.kill().ok();
        c.wait().ok();
        None
    }

    #[test]
    fn continuation_runs_with_ret_slot() {
        if let Some(v) = std::env::var_os(CHILD) {
            child(v == "1");
            return;
        }
        let out = parent(
            "jit::ec_tail_jump::continuation_runs_with_ret_slot",
            true,
            20,
        );
        assert!(
            out.as_deref().is_some_and(|s| s.contains("EC-TAIL-JUMP 1")),
            "{out:?}"
        );
    }

    #[test]
    fn continuation_never_runs_without_ret_slot() {
        if let Some(v) = std::env::var_os(CHILD) {
            child(v == "1");
            return;
        }
        let out = parent(
            "jit::ec_tail_jump::continuation_never_runs_without_ret_slot",
            false,
            3,
        );
        // without the slot the continuation never runs: the run loops, returns EC-TAIL-JUMP 0,
        // or (under investigation) the child faults
        assert!(
            !out.as_deref().is_some_and(|s| s.contains("EC-TAIL-JUMP 1")),
            "the continuation ran without ec_ret_slot: {out:?}"
        );
    }
}

#[cfg(test)]
mod hw_stub_tests {
    use crate::fpx::{FPCR_DZE, FPCR_IOE, FPCR_OFE};
    const HW: u32 = FPCR_IOE | FPCR_DZE | FPCR_OFE;

    fn stubs(hw: u32) -> (super::Stubs, usize) {
        let mut cache = super::CodeCache::new(super::CACHE_SIZE);
        let s = super::build_stubs(
            &mut cache,
            false,
            0,
            false,
            false,
            false,
            false,
            false,
            true,
            hw,
            false,
            false,
            false,
            false,
            false,
            super::FpMode::Plain,
            false,
            false,
            false,
            false,
        );
        let used = cache.used;
        std::mem::forget(cache);
        (s, used)
    }

    /// The hardware path's arming in [`super::fpcr_stub`]: run with w16 = MXCSR (and the
    /// state's MXCSR, which it reads the masks from), it decides FPCR = MXCSR's controls with
    /// IOE, DZE and OFE for exactly the unmasked ones among invalid, zero-divide and overflow
    /// that the host keeps, and nothing for denormal, underflow and precision (the interpreter's
    /// classes). Under qemu the enables do not stick, so only the decision (x16 at return) is
    /// checked; the caller's FPCR is put back before any float code runs.
    #[test]
    fn fpcr_stub_arms_the_unmasked_classes() {
        let mut bad = Vec::new();
        for hw in [HW, FPCR_IOE | FPCR_DZE, FPCR_DZE, FPCR_OFE, 0] {
            let (s, _) = stubs(hw);
            for (mx, classes) in [
                (0x1f80u32, 0),
                (0x1d80, FPCR_DZE),
                (0x1f00, FPCR_IOE),
                (0x1b80, FPCR_OFE),
                (0x1980, FPCR_DZE | FPCR_OFE),
                (0x1900, HW),
                (0x0000, HW),
                (0x1880, FPCR_DZE | FPCR_OFE),
                (0x1e80, 0),
                (0x0780, 0),
                (0x7900 | 1 << 15, HW),
            ] {
                let mut st = crate::state::CpuState::new();
                st.mxcsr = mx;
                let got: u64;
                // SAFETY: the stub reads the state through x28 and writes x16, x17, FPCR and
                // returns through x30 (declared); FPCR is restored in the same block.
                unsafe {
                    std::arch::asm!(
                        "mrs {save}, fpcr",
                        "blr {f}",
                        "msr fpcr, {save}",
                        save = out(reg) _,
                        f = in(reg) s.fpcr,
                        in("x28") &raw mut st,
                        inout("x16") mx as u64 => got,
                        out("x17") _,
                        out("x30") _,
                    )
                };
                let rmode = match (mx >> 13) & 3 {
                    1 => 2,
                    2 => 1,
                    r => r,
                } << 22;
                let want = rmode as u64 | (classes & hw) as u64;
                if got & !(1 << 24 | 1 << 15) != want {
                    bad.push(format!(
                        "hw {hw:#x} mxcsr {mx:#x}: {got:#x}, want {want:#x}"
                    ));
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Without [`super::Config::afp`], [`super::fpcr_stub`] never sets FPCR.FIZ, AH or NEP
    /// (bits 0-2), for every MXCSR's low 16 bits and reserved patterns above them, with and
    /// without the hardware trap stubs; with it, exactly FIZ for DAZ, AH and NEP.
    /// `x87f64::zone_free` relies on the first: it runs certified passes under
    /// the guest's FPCR, whose guard an AH = 1 would break (FMAX of a NaN), so it refuses under
    /// `Config::afp` (tests/x87_static.rs `x87_neon_zone_refuses_afp`).
    #[test]
    fn fpcr_stub_never_sets_afp_bits() {
        let mut bad = Vec::new();
        for (hw, afp) in [(HW, false), (0, false), (HW, true), (0, true)] {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let s = super::build_stubs(
                &mut cache,
                false,
                0,
                false,
                false,
                false,
                false,
                false,
                true,
                hw,
                false,
                false,
                false,
                afp,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            std::mem::forget(cache);
            for hi in [0u32, 0x1, 0x40, 0xff, 0xffff] {
                for lo in 0..=0xffffu32 {
                    let mx = hi << 16 | lo;
                    let mut st = crate::state::CpuState::new();
                    st.mxcsr = mx;
                    let got: u64;
                    // SAFETY: as in fpcr_stub_arms_the_unmasked_classes: the stub reads the
                    // state through x28, writes x16, x17 and FPCR, returns through x30; FPCR is
                    // restored in the same block.
                    unsafe {
                        std::arch::asm!(
                            "mrs {save}, fpcr",
                            "blr {f}",
                            "msr fpcr, {save}",
                            save = out(reg) _,
                            f = in(reg) s.fpcr,
                            in("x28") &raw mut st,
                            inout("x16") mx as u64 => got,
                            out("x17") _,
                            out("x30") _,
                        )
                    };
                    let want = if afp { (mx as u64 >> 6) & 1 | 6 } else { 0 };
                    if got & 0x7 != want && bad.len() < 8 {
                        bad.push(format!(
                            "hw {hw:#x} afp {afp} mxcsr {mx:#x}: FPCR {got:#x}, bits 0-2 want \
                             {want:#x}"
                        ));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// [`super::Config::afp`]: the stub decides FPCR = RMode | FZ for FTZ |
    /// FIZ for DAZ | AH | NEP (and the hardware path's enables), never IDE: FTZ alone and DAZ
    /// alone are exact under AFP. Only the decision (x16 at return) is checked: FEAT_AFP's bits
    /// do not stick on M1-M3 (RES0 there), and the caller's FPCR is put back at once.
    #[test]
    fn fpcr_stub_under_afp() {
        let mut bad = Vec::new();
        for hw in [0, HW] {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let s = super::build_stubs(
                &mut cache,
                false,
                0,
                false,
                false,
                false,
                false,
                false,
                true,
                hw,
                false,
                false,
                false,
                true,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            std::mem::forget(cache);
            for mx in [
                0x1f80u32, 0x1fc0, 0x9f80, 0x9fc0, 0x3f80, 0x5f80, 0x7fc0, 0xdf00,
            ] {
                let mut st = crate::state::CpuState::new();
                st.mxcsr = mx;
                let got: u64;
                // SAFETY: as fpcr_stub_arms_the_unmasked_classes.
                unsafe {
                    std::arch::asm!(
                        "mrs {save}, fpcr",
                        "blr {f}",
                        "msr fpcr, {save}",
                        save = out(reg) _,
                        f = in(reg) s.fpcr,
                        in("x28") &raw mut st,
                        inout("x16") mx as u64 => got,
                        out("x17") _,
                        out("x30") _,
                    )
                };
                let rmode = match (mx >> 13) & 3 {
                    1 => 2,
                    2 => 1,
                    r => r,
                } << 22;
                let unmasked = |m: u32, e: u32| if mx & m == 0 { e } else { 0 };
                let classes = unmasked(0x80, FPCR_IOE)
                    | unmasked(0x200, FPCR_DZE)
                    | unmasked(0x400, FPCR_OFE);
                let want = rmode as u64
                    | (((mx >> 15) & 1) as u64) << 24
                    | ((mx >> 6) & 1) as u64
                    | 6
                    | (classes & hw) as u64;
                if got != want {
                    bad.push(format!(
                        "hw {hw:#x} mxcsr {mx:#x}: {got:#x}, want {want:#x}"
                    ));
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// What arming costs in the stubs: 6 words in [`super::fpcr_stub`] (a load, an EOR,
    /// two shifts and two inserts), 5 at the inline ARM64EC call stub (and 5 more at its
    /// `inline_ret` continuation when enabled: MRS, AND, CBZ, AND and MSR to drop the trap
    /// enables before native code), and 2 at each of the two i386 native-call stubs (every enable
    /// cleared: an AND, CBZ, MRS, AND and MSR instead of TBZ, AND and MSR); nothing without
    /// enables, so a host without them builds the stubs it built before.
    #[test]
    fn hw_stub_cost() {
        let words = |hw, track| {
            let mut a = super::Asm::new();
            super::fpcr_stub(&mut a, track, track, hw, false, super::FpMode::Plain);
            a.pos() / 4
        };
        for track in [false, true] {
            assert_eq!(words(HW, track) - words(0, track), 6);
            assert_eq!(words(FPCR_IOE | FPCR_DZE, track) - words(0, track), 6);
            assert_eq!(words(FPCR_DZE, track) - words(0, track), 4);
        }
        let build = |hw, inline_ret| {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let s = super::build_stubs(
                &mut cache,
                inline_ret,
                0,
                false,
                false,
                false,
                false,
                false,
                true,
                hw,
                false,
                false,
                false,
                false,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            let used = cache.used;
            std::mem::forget(cache);
            (s, used)
        };
        // Exact unrounded byte delta (`fpcr` is at offset 0 and `save_cf` is appended last and
        // hw-independent) plus the 16-byte-rounded `cache.used` check (pinning `save_cf` too):
        // 6 in `fpcr_stub` + 5 in `ec_call` (+ 5 in `inline_ret`) + 2*2 in `ncall`/`ncall_leaf`.
        for (inline_ret, exact_words) in [(false, 6 + 5 + 2 * 2), (true, 6 + 5 + 5 + 2 * 2)] {
            let (s_off, off) = build(0, inline_ret);
            let (s_on, on) = build(HW, inline_ret);
            let exact = 4 * exact_words;
            assert_eq!(
                (s_on.save_cf - s_on.fpcr) - (s_off.save_cf - s_off.fpcr),
                exact,
                "inline_ret={inline_ret}"
            );
            assert!(
                on.abs_diff(off + exact) < 16,
                "inline_ret={inline_ret}: {}",
                on - off
            );
        }
    }
}

#[cfg(test)]
mod ring2_tests {
    /// The SPLIT_WIDEN test hook changes the stubs only while it is set (the same
    /// words before and after, other words with it) and never the codegen key (it is not part
    /// of Config). Runs in a child process because `SPLIT_WIDEN` is process-wide and changes the
    /// stubs sibling tests build concurrently.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_split_widen_hook_off_leaves_the_stubs_alone() {
        use std::sync::atomic::Ordering::Relaxed;
        const CHILD: &str = "VMMATE_TEST_SPLIT_WIDEN_CHILD";
        const MARKER: &str = "SPLIT-WIDEN-CHILD checked";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "jit::ring2_tests::the_split_widen_hook_off_leaves_the_stubs_alone",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .expect("child");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stdout.contains(MARKER),
                "status {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status
            );
            return;
        }
        let cfg = super::Config::default();
        let build = || {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let start = cache.cursor();
            let _ = super::build_stubs(
                &mut cache,
                true,
                0,
                true,
                false,
                false,
                false,
                false,
                true,
                0,
                true,
                true,
                false,
                false,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            let end = cache.cursor();
            // SAFETY: the stubs just written to this cache, never freed (forget below).
            let words: Vec<u32> = (start..end)
                .step_by(4)
                .map(|a| unsafe { std::ptr::read_volatile(a as *const u32) })
                .collect();
            std::mem::forget(cache);
            words
        };
        let key = super::tc::codegen_key(&cfg);
        let off = build();
        super::SPLIT_WIDEN.store(64, Relaxed);
        let widened = build();
        let key_widened = super::tc::codegen_key(&cfg);
        super::SPLIT_WIDEN.store(0, Relaxed);
        assert_eq!(build(), off, "the stubs after the hook was set and cleared");
        assert_ne!(widened, off, "the hook changed nothing");
        assert_eq!(key, key_widened, "the codegen key with the hook set");
        println!("{MARKER}");
    }

    /// ec_call and the inline RET clear the in-emulator byte with a release store
    /// (STLURB) under `Config::split_lock_exact` and a plain STRB without it.
    #[test]
    fn split_exact_clears_the_in_emulator_byte_with_a_release_store() {
        let byte = crate::state::off::PENDING + 1;
        let stlurb = 0x1900_0000 | (byte & 0x1ff) << 12 | super::ST << 5 | 31;
        let strb = 0x3900_0000 | byte << 10 | super::ST << 5 | 31;
        let mut counts = vec![];
        for exact in [false, true] {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let start = cache.cursor();
            let _ = super::build_stubs(
                &mut cache,
                true,
                0,
                true,
                false,
                false,
                false,
                false,
                true,
                0,
                exact,
                true,
                false,
                false,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            let end = cache.cursor();
            // SAFETY: the stubs just written to this cache, which is never freed (forget below).
            let word = |a: usize| unsafe { std::ptr::read_volatile(a as *const u32) };
            let count = |w: u32| (start..end).step_by(4).filter(|&a| word(a) == w).count();
            counts.push((count(stlurb), count(strb)));
            std::mem::forget(cache);
        }
        assert_eq!(counts[0].0, 0, "STLURB without split_exact: {counts:?}");
        assert_eq!(
            counts[1].0, 2,
            "ec_call's and the inline RET's STLURB under split_exact: {counts:?}"
        );
        assert_eq!(
            counts[0].1 - counts[1].1,
            2,
            "the two STRBs replaced: {counts:?}"
        );
    }

    use super::data::RING_SIZE;

    /// Of a thread's ring mapping only the host pages holding the spare
    /// slot, the ring and the sentinel are accessible. Each address is touched by the kernel
    /// (write(2) from it into a pipe): EFAULT for the guard pages, no signal in this process.
    #[test]
    fn ring_mapping_has_guard_pages() {
        let (m, ring) = super::ring_map();
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mut fd = [0i32; 2];
        // SAFETY: fd has room for the two descriptors.
        assert_eq!(unsafe { libc::pipe(fd.as_mut_ptr()) }, 0);
        let touch = |a: usize| {
            // SAFETY: write(2) only reads the byte at a, and reports an unmapped or
            // inaccessible one as EFAULT.
            let n = unsafe { libc::write(fd[1], a as *const libc::c_void, 1) };
            if n == 1 {
                return Ok(());
            }
            Err(std::io::Error::last_os_error().raw_os_error())
        };
        let top = ring + RING_SIZE;
        let mut bad = Vec::new();
        for (a, ok) in [
            (ring - 16, true),
            (ring, true),
            (top - 1, true),
            (top + 15, true),
            (ring - page, true),
            (top + page - 1, true),
            (ring - page - 1, false),
            (top + page, false),
            (m, ring - page == m),
            (m + super::RING_MAP - 1, top + page == m + super::RING_MAP),
        ] {
            let got = touch(a);
            if got.is_ok() != ok || got.is_err_and(|e| e != Some(libc::EFAULT)) {
                bad.push(format!(
                    "{a:#x} (ring {:+}): {got:?}",
                    a as isize - ring as isize
                ));
            }
        }
        // SAFETY: our own descriptors and mapping.
        unsafe {
            libc::close(fd[0]);
            libc::close(fd[1]);
            libc::munmap(m as *mut libc::c_void, super::RING_MAP);
        }
        assert!(bad.is_empty(), "page {page:#x}: {}", bad.join(", "));
    }

    /// Under `Config::dispatch2` and `Config::split_lock_exact` the resume
    /// stub's kicked exit (its CBNZ on the pending word) starts with the clamp the indirect
    /// stub starts with, so a hit on the sentinel never leaves the cursor past the ring's top.
    #[test]
    fn resume_kicked_exit_clamps_the_cursor() {
        let mut cache = super::CodeCache::new(super::CACHE_SIZE);
        let s = super::build_stubs(
            &mut cache,
            false,
            0,
            true,
            false,
            false,
            false,
            false,
            true,
            0,
            true,
            true,
            true,
            false,
            false,
            super::FpMode::Plain,
            false,
            false,
            false,
            false,
        );
        // SAFETY: the stubs just written to this cache, which is never freed (forget below).
        let word = |a: usize| unsafe { std::ptr::read_volatile(a as *const u32) };
        let cbnz = (0..64)
            .map(|k| s.resume + 4 * k)
            .find(|&a| word(a) & 0xff00_001f == 0x3500_0011)
            .expect("the resume stub's CBNZ w17");
        let off = ((word(cbnz) << 8) as i32 >> 13) as isize * 4;
        let kicked = (cbnz as isize + off) as usize;
        let got: Vec<u32> = (0..3).map(|k| word(kicked + 4 * k)).collect();
        let clamp: Vec<u32> = (0..3).map(|k| word(s.indirect + 4 * k)).collect();
        std::mem::forget(cache);
        assert_eq!(got, clamp, "kicked exit at resume+{:#x}", kicked - s.resume);
    }

    /// With `Config::split_asym` (where the host has the stopper's barrier) the
    /// stubs have none of the three DMBs on returns from native code (the resume stub's before
    /// its kicked check, ec_call's and the inline RET's late paths); without it all three.
    #[test]
    fn split_asym_leaves_the_native_return_dmbs_out() {
        const DMB_ISH: u32 = 0xD503_3BBF;
        let mut dmbs = vec![];
        for asym in [false, true] {
            let cfg = super::Config {
                split_asym: asym,
                ..super::Config::default()
            };
            assert!(cfg.split_lock_exact);
            crate::mem::set_split_asym(cfg.split_asym);
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let start = cache.cursor();
            let s = super::build_stubs(
                &mut cache,
                true,
                0,
                true,
                false,
                false,
                false,
                false,
                true,
                0,
                true,
                cfg.split_dmb(),
                false,
                false,
                false,
                super::FpMode::Plain,
                false,
                false,
                false,
                false,
            );
            let end = cache.cursor();
            // SAFETY: the stubs just written to this cache, which is never freed (forget below).
            let word = |a: usize| unsafe { std::ptr::read_volatile(a as *const u32) };
            let cbnz = (0..64)
                .map(|k| s.resume + 4 * k)
                .find(|&a| word(a) & 0xff00_001f == 0x3500_0011)
                .expect("the resume stub's CBNZ w17");
            let in_resume = (s.resume..cbnz).step_by(4).any(|a| word(a) == DMB_ISH);
            let all = (start..end)
                .step_by(4)
                .filter(|&a| word(a) == DMB_ISH)
                .count();
            std::mem::forget(cache);
            let dmb = !(asym && crate::mem::split_asym_ready());
            assert_eq!(cfg.split_dmb(), dmb);
            assert_eq!(in_resume, dmb, "the resume stub's DMB, split_asym {asym}");
            dmbs.push(all);
        }
        let want = if crate::mem::split_asym_ready() { 3 } else { 0 };
        assert_eq!(
            dmbs[0] - dmbs[1],
            want,
            "DMB ISH words in the stubs: {dmbs:?}"
        );
    }
}

#[cfg(test)]
mod carrier_stub_tests {
    use super::translate::flags2::nzcv_writer;

    /// NZCV-CARRIER (contract inv. 2, plan §6 item 10): the transfer stubs leave NZCV alone
    /// with the switch on: the indirect stub (its ring clamp, table probe, EC bitmap and the
    /// record form of its miss), the resume stub from its MSR NZCV to its RET into the
    /// continuation, and the FPCR stub; MRS NZCV reads it only. `Stubs::carrier_dyn` is a
    /// carrier-producing stub (not a transfer stub): its handled return epilogue (`movz w17, #1`
    /// to `RET`) must also leave the computed NZCV untouched.
    #[test]
    fn transfer_stubs_are_nzcv_transparent() {
        for (ring2, hw) in [(false, 0), (true, 0), (true, 1 << 8)] {
            let mut cache = super::CodeCache::new(super::CACHE_SIZE);
            let s = super::build_stubs(
                &mut cache,
                true,
                0,
                true,
                false,
                true,
                true,
                true,
                true,
                hw,
                true,
                true,
                ring2,
                false,
                true,
                super::FpMode::Plain,
                true,
                false,
                false,
                false,
            );
            let end = cache.cursor();
            let list = s.list();
            let stub_end = |start: usize| {
                list.iter()
                    .copied()
                    .filter(|&a| a > start)
                    .min()
                    .unwrap_or(end)
            };
            // SAFETY: the stubs just written to this cache, which is never freed (forget below).
            let word = |a: usize| unsafe { std::ptr::read_volatile(a as *const u32) };
            // (system instructions: only MSR NZCV and the PSTATE flag forms CFINV, XAFLAG and
            // AXFLAG write it; MRS and MSR FPCR/FPSR do not)
            let writes = |a: usize| {
                let w = word(a);
                if w >> 22 == 0b11_0101_0100 {
                    return w & !0x1f == 0xd51b_4200 || w & !0x60 == 0xd500_401f;
                }
                nzcv_writer(w)
            };
            let ind_end = stub_end(s.indirect);
            let fpcr_end = stub_end(s.fpcr);
            let cdyn_end = stub_end(s.carrier_dyn);
            assert!(ind_end > s.indirect && fpcr_end > s.fpcr && cdyn_end > s.carrier_dyn);
            let bad_ind: Vec<usize> = (s.indirect..ind_end)
                .step_by(4)
                .filter(|&a| writes(a))
                .collect();
            let bad_fpcr: Vec<usize> = (s.fpcr..fpcr_end)
                .step_by(4)
                .filter(|&a| writes(a))
                .collect();
            let msr = (s.resume..s.resume + 4 * 64)
                .step_by(4)
                .find(|&a| word(a) & !0x1f == 0xd51b_4200)
                .expect("the resume stub's MSR NZCV");
            let ret = (msr..msr + 4 * 32)
                .step_by(4)
                .find(|&a| word(a) & 0xffff_fc1f == 0xd65f_0000)
                .expect("the resume stub's RET");
            let bad_resume: Vec<usize> = (msr + 4..ret).step_by(4).filter(|&a| writes(a)).collect();
            // `carrier_dyn`: two return epilogues — fallback (`movz w17, #0; ret`) and handled
            // (`movz w17, #1; ret`). Once a handled arm computes NZCV and branches to `done`,
            // nothing through `ret` may clobber NZCV.
            let cdyn_rets: Vec<usize> = (s.carrier_dyn..cdyn_end)
                .step_by(4)
                .filter(|&a| word(a) & 0xffff_fc1f == 0xd65f_0000)
                .collect();
            let fall = (s.carrier_dyn..cdyn_end)
                .step_by(4)
                .find(|&a| word(a) == 0x5280_0011)
                .expect("carrier_dyn fallback movz w17, #0");
            let fall_ret = (fall..cdyn_end)
                .step_by(4)
                .find(|&a| word(a) & 0xffff_fc1f == 0xd65f_0000)
                .expect("carrier_dyn fallback RET");
            let done = (fall_ret + 4..cdyn_end)
                .step_by(4)
                .find(|&a| word(a) == 0x5280_0031)
                .expect("carrier_dyn handled movz w17, #1");
            let done_ret = (done..cdyn_end)
                .step_by(4)
                .find(|&a| word(a) & 0xffff_fc1f == 0xd65f_0000)
                .expect("carrier_dyn handled RET");
            assert_eq!(
                cdyn_rets,
                vec![fall_ret, done_ret],
                "carrier_dyn unexpected RET layout"
            );
            let bad_cdyn: Vec<usize> = (fall..fall_ret)
                .step_by(4)
                .chain((done..done_ret).step_by(4))
                .filter(|&a| writes(a))
                .collect();
            std::mem::forget(cache);
            assert!(
                bad_ind.is_empty()
                    && bad_fpcr.is_empty()
                    && bad_resume.is_empty()
                    && bad_cdyn.is_empty(),
                "ring2 {ring2} hw {hw:#x}: NZCV written at indirect {:x?} fpcr {:x?} resume {:x?} carrier_dyn {:x?}",
                bad_ind.iter().map(|a| a - s.indirect).collect::<Vec<_>>(),
                bad_fpcr.iter().map(|a| a - s.fpcr).collect::<Vec<_>>(),
                bad_resume.iter().map(|a| a - s.resume).collect::<Vec<_>>(),
                bad_cdyn
                    .iter()
                    .map(|a| a - s.carrier_dyn)
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[cfg(test)]
mod func_switch_tests {
    use super::{Config, FuncSwitches, UNIT_CAP_DEFAULT, UNIT_CAP_MAX, func_from};

    fn f(func: &str, sm: &str, f2: &str, ywb: &str, unit: &str) -> FuncSwitches {
        fn o(v: &str) -> Option<&str> {
            (!v.is_empty()).then_some(v)
        }
        func_from(o(func), o(sm), o(f2), o(ywb), o(unit))
    }

    const OFF: FuncSwitches = FuncSwitches {
        statemap: false,
        flags2: false,
        ywb: false,
        unit_cap: 0,
    };
    const ALL: FuncSwitches = FuncSwitches {
        statemap: true,
        flags2: true,
        ywb: true,
        unit_cap: UNIT_CAP_DEFAULT,
    };

    #[test]
    fn unset_is_off() {
        assert_eq!(f("", "", "", "", ""), OFF);
        assert_eq!(f("", "0", "0", "0", "0"), OFF);
    }

    #[test]
    fn each_switch_alone() {
        let sm = FuncSwitches {
            statemap: true,
            ..OFF
        };
        assert_eq!(f("", "1", "", "", ""), sm);
        assert_eq!(f("", "1", "1", "", ""), FuncSwitches { flags2: true, ..sm });
        assert_eq!(f("", "1", "", "1", ""), FuncSwitches { ywb: true, ..sm });
        assert_eq!(
            f("", "", "", "", "1"),
            FuncSwitches {
                unit_cap: UNIT_CAP_DEFAULT,
                ..OFF
            }
        );
        // only "1" turns a switch on
        assert_eq!(f("", "2", "yes", "true", "on"), OFF);
    }

    #[test]
    fn flags2_and_ywb_need_statemap() {
        assert_eq!(f("", "", "1", "1", ""), OFF);
        assert_eq!(f("", "0", "1", "1", ""), OFF);
        assert_eq!(
            f("1", "0", "1", "1", ""),
            FuncSwitches {
                unit_cap: UNIT_CAP_DEFAULT,
                ..OFF
            }
        );
    }

    #[test]
    fn unit_cap_is_clamped() {
        let cap = |v: &str| f("", "", "", "", v).unit_cap;
        assert_eq!(cap("1,64"), 64);
        assert_eq!(cap("1, 1024"), 1024);
        assert_eq!(cap("1,4"), 16);
        assert_eq!(cap("1,100000"), UNIT_CAP_MAX);
        assert_eq!(cap("1,x"), 0);
        assert_eq!(cap("2,64"), 0);
        assert_eq!(cap("0,64"), 0);
    }

    #[test]
    fn func_1_turns_all_on_and_0_kills_each() {
        assert_eq!(f("1", "", "", "", ""), ALL);
        assert_eq!(f("1", "1", "1", "1", "1"), ALL);
        assert_eq!(
            f("1", "", "0", "", ""),
            FuncSwitches {
                flags2: false,
                ..ALL
            }
        );
        assert_eq!(f("1", "", "", "0", ""), FuncSwitches { ywb: false, ..ALL });
        assert_eq!(f("1", "", "", "", "0"), FuncSwitches { unit_cap: 0, ..ALL });
        // a cap named by UNIT holds under FUNC=1
        assert_eq!(
            f("1", "", "", "", "1,2048"),
            FuncSwitches {
                unit_cap: 2048,
                ..ALL
            }
        );
    }

    #[test]
    fn func_0_wins_over_everything() {
        assert_eq!(f("0", "1", "1", "1", "1,1024"), OFF);
        assert_eq!(f("0", "", "", "", ""), OFF);
    }

    #[test]
    fn other_func_values_are_unset() {
        assert_eq!(f("2", "", "", "", ""), OFF);
        assert_eq!(
            f("on", "1", "", "", ""),
            FuncSwitches {
                statemap: true,
                ..OFF
            }
        );
    }

    /// OPT-OCTANE-JIT FALLSB: off in Config::default (the tests' baseline), its lever turns on
    /// the Jcc chains it acts under, and Config's Debug (the codegen key) carries every switch
    /// (FALLSB_F2's too, which "every" leaves off).
    #[test]
    fn fallsb_levers() {
        let c = Config::default();
        assert!(!c.fallsb && !c.fallsb_back && !c.fallsb_f2);
        assert!(!c.with_levers("every").expect("every").fallsb_f2);
        let l = c
            .with_levers("fallsb,fallsb_back,fallsb_f2")
            .expect("fallsb levers");
        assert!(l.fallsb && l.fallsb_back && l.fallsb_f2 && l.nzcv_into_jcc);
        let d = format!("{l:?}");
        assert!(
            d.contains("fallsb: true")
                && d.contains("fallsb_back: true")
                && d.contains("fallsb_f2: true"),
            "{d}"
        );
        assert!(format!("{c:?}").contains("fallsb_f2: false"));
    }

    /// OPT-X64 S1 VRA: off in Config::default and "every"; its lever turns it on and Config's
    /// Debug (the codegen key) carries it.
    #[test]
    fn vra_lever() {
        let c = Config::default();
        assert!(!c.vra);
        assert!(!c.with_levers("every").expect("every").vra);
        let l = c.with_levers("vra").expect("vra lever");
        assert!(l.vra);
        assert!(format!("{l:?}").contains("vra: true"));
        assert!(format!("{c:?}").contains("vra: false"));
    }

    #[test]
    fn levers_and_debug() {
        let c = Config::default();
        assert_eq!(
            (c.statemap, c.flags2, c.ywb, c.unit_cap),
            (false, false, false, 0)
        );
        let l = Config::default()
            .with_levers("statemap,flags2,ywb,unit")
            .expect("tier3 levers");
        assert_eq!(
            (l.statemap, l.flags2, l.ywb, l.unit_cap),
            (true, true, true, UNIT_CAP_DEFAULT)
        );
        assert!(l.flags2_on() && l.ywb_on());
        let lone = Config::default()
            .with_levers("flags2,ywb")
            .expect("tier3 levers");
        assert!(!lone.flags2_on() && !lone.ywb_on());
        // Config's Debug carries each switch (tc::codegen_key keys the canonical Config, with
        // them all off: TIER3 option A, jit/unitrt.rs)
        let d = format!("{l:?}");
        for k in [
            "statemap: true",
            "flags2: true",
            "ywb: true",
            "unit_cap: 512",
        ] {
            assert!(d.contains(k), "{k} missing from {d}");
        }
    }
}

#[cfg(test)]
mod ind_probe_stub_tests {
    use super::a64::{self, Asm};
    use super::hitindex::HitIndex;
    use super::{CodeCache, HostSlot, TBL, data};

    /// The probe's code as the stub runs it, called as `f(target, data) -> k`: k for a hit on
    /// an entry whose host is landing k, 0 for a miss.
    struct Probe {
        f: extern "C" fn(u64, *const u8) -> u64,
        landings: Vec<usize>,
        _cache: CodeCache,
    }

    fn probe(n: usize) -> Probe {
        let mut a = Asm::new();
        a.stp_pre(TBL, 30, a64::SP, -16);
        a.mov(true, TBL, 1);
        a.mov(true, 16, 0);
        super::hit_index_probe(&mut a, false);
        a.movz(true, 0, 0, 0);
        a.ldp_post(TBL, 30, a64::SP, 16);
        a.ret();
        let mut offs = Vec::new();
        for k in 1..=n {
            offs.push(a.pos());
            a.movz(true, 0, k as u32, 0);
            a.ldp_post(TBL, 30, a64::SP, 16);
            a.ret();
        }
        let mut cache = CodeCache::new(super::CACHE_SIZE);
        let at = cache.push(&a.code);
        // SAFETY: the code just pushed: a function of the C ABI (x23 and x30 saved and restored).
        let f = unsafe { std::mem::transmute::<usize, extern "C" fn(u64, *const u8) -> u64>(at) };
        Probe {
            f,
            landings: offs.iter().map(|o| at + o).collect(),
            _cache: cache,
        }
    }

    /// A data area whose HitIndex slot holds `h`'s base.
    fn area(h: &HitIndex) -> Box<[u128]> {
        let mut area = vec![0u128; data::SIZE / 16].into_boxed_slice();
        let d = area.as_mut_ptr() as *mut u8;
        // SAFETY: the slot inside the area, 8-byte aligned.
        unsafe { *(d.add(HostSlot::HitIndex.off() as usize) as *mut u64) = h.base() as u64 };
        area
    }

    /// n keys that share one set (the index's hash, as the stub computes it).
    fn same_set(n: usize) -> Vec<u64> {
        let set = |g: u64| g.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48;
        let s0 = set(0x40_1000);
        (0x40_1000u64..).filter(|&g| set(g) == s0).take(n).collect()
    }

    /// OCTANE-JIT 2.1 part 2: the stub's probe finds what HitIndex::get finds, and nothing else:
    /// hits in every way, misses, a removed entry, an older generation, the wrap's zeroing, a
    /// null target and targets that differ from a key only in the generation's bits.
    #[test]
    fn the_stub_probe_finds_what_the_index_holds() {
        let h = HitIndex::new();
        let a = area(&h);
        let d = a.as_ptr() as *const u8;
        let p = probe(super::hitindex::WAYS + 2);
        let run = |g: u64| (p.f)(g, d);
        let keys = same_set(super::hitindex::WAYS);
        assert_eq!(run(keys[0]), 0, "empty");
        for (k, &g) in keys.iter().enumerate() {
            h.insert(g, p.landings[k]);
        }
        for (k, &g) in keys.iter().enumerate() {
            assert_eq!(run(g), k as u64 + 1, "way of key {k}");
            assert_eq!(h.get(g), Some(p.landings[k]));
        }
        let other = 0x7ff6_0000_1000u64;
        assert_eq!(run(other), 0, "a key of another set");
        h.remove(keys[3]);
        assert_eq!(run(keys[3]), 0, "removed");
        assert_eq!(run(keys[4]), 5);
        // an older generation's entries are dead to the probe
        h.clear();
        for &g in &keys {
            assert_eq!(run(g), 0, "older generation");
        }
        h.insert(keys[2], p.landings[9]);
        assert_eq!(run(keys[2]), 10);
        // an entry of generation 1 left in its set after the clear to 2 (no wrap): the target
        // r | (1 ^ 2) << 48 gives its stored key, and is no hit
        assert_eq!(h.generation_now(), 2);
        assert_eq!(run(keys[4] | (1 ^ 2) << 48), 0);
        assert_eq!(run(keys[0] | (1 ^ 2) << 48), 0);
        // null, and rips with the key's generation bits: never a match
        assert_eq!(run(0), 0);
        h.insert(0, p.landings[0]);
        assert_eq!(run(0), 0);
        // the generation's last value before the wrap: an ORR-built key would match these
        while h.generation_now() != 0xffff {
            h.clear();
        }
        h.insert(keys[1], p.landings[1]);
        assert_eq!(run(keys[1]), 2);
        // keys[2]'s entry of generation 2 is still in its set: x16 = r | (2 ^ 0xffff) << 48 gives
        // its stored key
        assert_eq!(run(keys[2] | (2 ^ 0xffff) << 48), 0);
        assert_eq!(run(keys[1] | 0xffff << 48), 0);
        assert_eq!(run(keys[1] | 1 << 48), 0);
        assert_eq!(run(keys[1] ^ 1 << 63), 0);
        // the wrap zeroes every entry: generation 1 again, and nothing matches
        h.clear();
        assert_eq!(h.generation_now(), 1);
        assert_eq!(run(keys[1]), 0);
        h.insert(keys[1], p.landings[2]);
        assert_eq!(run(keys[1]), 3);
    }

    /// The probe's static words: 33 in the shared indirect stub (39 with Config::count_ind),
    /// none of them in any block.
    #[test]
    fn the_probe_is_33_words() {
        let words = |probe: bool, count: bool| {
            let mut a = Asm::new();
            if probe {
                super::hit_index_probe(&mut a, count);
            }
            a.code.len()
        };
        assert_eq!(words(true, false) - words(false, false), 33);
        assert_eq!(
            words(true, true) - words(false, true),
            33 + super::ic::COUNT_WORDS
        );
    }

    /// OPT-OCTANE S-1b: with `jcc_sink` + `v8_codegen` on, translating V8-shaped
    /// Jcc blocks (Layout (a), Layout (b), both-dead, both-live) must not multiply `live_in`
    /// calls, `ahead`, `dry_reads` or `dry_bytes` compared with switches off.
    #[test]
    fn s1b_jcc_sink_live_in_and_ahead_match_switch_off() {
        // Four V8-shaped block-ending Jcc snippets (x86-64 machine code):
        // Layout (a): add edi, esi; jz +7; xor eax, eax; ret; nop*4; adc eax, 0; ret
        let layout_a: &[u8] = &[
            0x01, 0xf7, // add edi, esi
            0x74, 0x07, // jz +7 (to adc)
            0x31, 0xc0, // xor eax, eax (fall-through dead)
            0xc3, // ret
            0x90, 0x90, 0x90, 0x90, // pad
            0x83, 0xd0, 0x00, // adc eax, 0 (taken reads CF)
            0xc3, // ret
        ];
        // Layout (b): add edi, esi; jnz +7; adc eax, 0; ret; nop*3; xor eax, eax; ret
        let layout_b: &[u8] = &[
            0x01, 0xf7, // add edi, esi
            0x75, 0x07, // jnz +7 (to xor)
            0x83, 0xd0, 0x00, // adc eax, 0 (fall-through reads CF)
            0xc3, // ret
            0x90, 0x90, 0x90, // pad
            0x31, 0xc0, // xor eax, eax (taken dead)
            0xc3, // ret
        ];
        // Both dead (intervening mov defeats elide):
        // add edi, esi; mov edx, ecx; jz +7; xor eax, eax; ret; nop*4; xor ebx, ebx; ret
        let both_dead: &[u8] = &[
            0x01, 0xf7, // add edi, esi
            0x89, 0xca, // mov edx, ecx
            0x74, 0x07, // jz +7 (to xor ebx, ebx)
            0x31, 0xc0, // xor eax, eax
            0xc3, // ret
            0x90, 0x90, 0x90, 0x90, // pad
            0x31, 0xdb, // xor ebx, ebx
            0xc3, // ret
        ];
        // Both live:
        // add edi, esi; jz +7; adc eax, 0; ret; nop*3; adc ebx, 0; ret
        let both_live: &[u8] = &[
            0x01, 0xf7, // add edi, esi
            0x74, 0x07, // jz +7 (to adc ebx, 0)
            0x83, 0xd0, 0x00, // adc eax, 0
            0xc3, // ret
            0x90, 0x90, 0x90, // pad
            0x83, 0xd3, 0x00, // adc ebx, 0
            0xc3, // ret
        ];

        let map = |bytes: &[u8]| -> u64 {
            // SAFETY: fresh anonymous RW mapping, leaked for unit test.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    0x4000,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            // SAFETY: `p` is 16 KiB writable and `bytes` fits within one page.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
            p as u64
        };

        let make_cfg = |on: bool| {
            let mut c = super::Config::default()
                .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend")
                .expect("levers");
            c.jcc_sink = on;
            c.v8_codegen = on;
            c
        };

        let run = |rip: u64, on: bool, track_reads: bool, warm: bool| {
            let mut j = super::Jit::new(make_cfg(on));
            j.track_reads = track_reads;
            if warm {
                let _ = super::translate::translate(&mut j, rip).expect("warmup");
            }
            j.ahead.clear();
            j.dry_reads.clear();
            j.dry_bytes.clear();
            j.live_in_calls = 0;
            j.live_in_misses = 0;
            let _ = super::translate::translate(&mut j, rip).expect("translate");
            (
                j.live_in_calls,
                j.live_in_misses,
                j.ahead.len(),
                j.dry_reads.len(),
                j.dry_bytes.len(),
            )
        };

        for (name, bytes) in [
            ("layout_a", layout_a),
            ("layout_b", layout_b),
            ("both_dead", both_dead),
            ("both_live", both_live),
        ] {
            let rip = map(bytes);
            for track_reads in [false, true] {
                for warm in [false, true] {
                    let off = run(rip, false, track_reads, warm);
                    let on = run(rip, true, track_reads, warm);
                    assert_eq!(
                        on, off,
                        "{name} (track_reads={track_reads}, warm={warm}): S-1 on (calls, misses, ahead, dry_reads, dry_bytes) = {on:?} vs off = {off:?}"
                    );
                }
            }
        }
    }

    /// Under `fault_flags`, a native-bound address (entered directly or by falling
    /// through from a predecessor) reads every arithmetic flag at entry even when its x86 body
    /// starts with a full flag writer (`xor eax, eax`); without `fault_flags` or after
    /// `unbind_native` it is 0 again.
    #[test]
    fn native_bound_live_in_respects_fault_flags_and_unbind() {
        // SAFETY: plain libc page-size query.
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        assert!(ps >= 0x1000);
        // SAFETY: fresh anonymous RW page, made read-only below and unmapped before return.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                ps,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        // `nop` at `addr - 1` (falls through into `addr`) followed by `xor eax, eax; ret`.
        let code: [u8; 4] = [0x90, 0x31, 0xc0, 0xc3];
        let off = 16usize;
        // SAFETY: `off - 1 + code.len() <= ps` inside our own RW mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), (p as *mut u8).add(off - 1), code.len());
            assert_eq!(libc::mprotect(p, ps, libc::PROT_READ), 0);
        }
        let addr = p as u64 + off as u64;
        let nb = super::native::NativeBind {
            f: None,
            ctx: 0,
            intrinsic: super::native::Intrinsic::Wcslen,
            leaf: false,
            head: 0,
            keep: 0,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };

        // 1. With `fault_flags = true`: unbound -> 0, bound -> ARITH at `addr` and at `addr - 1`
        //    falling through into it (invalidating the prior 0 memo), unbound again -> 0 for both
        //    (invalidating the ARITH memos).
        let mut j = super::Jit::new(super::Config {
            bits32: true,
            fault_flags: true,
            ..super::Config::default()
        });
        assert_eq!(j.live_in(addr, 2), 0);
        assert_eq!(j.live_in_readonly(addr, 2), 0);
        assert_eq!(j.live_in(addr - 1, 2), 0);
        assert_eq!(j.live_in_readonly(addr - 1, 2), 0);

        j.bind_native(addr, nb);
        assert_eq!(j.live_in(addr, 2), crate::state::fl::ARITH);
        assert_eq!(j.live_in_readonly(addr, 2), crate::state::fl::ARITH);
        assert_eq!(j.live_in(addr - 1, 2), crate::state::fl::ARITH);
        assert_eq!(j.live_in_readonly(addr - 1, 2), crate::state::fl::ARITH);

        j.unbind_native(addr);
        assert_eq!(j.live_in(addr, 2), 0);
        assert_eq!(j.live_in_readonly(addr, 2), 0);
        assert_eq!(j.live_in(addr - 1, 2), 0);
        assert_eq!(j.live_in_readonly(addr - 1, 2), 0);

        // 2. With `fault_flags = false`: bound entry and fall-through stay 0 (dead-entry
        //    reset preserved).
        let mut j_off = super::Jit::new(super::Config {
            bits32: true,
            fault_flags: false,
            ..super::Config::default()
        });
        j_off.bind_native(addr, nb);
        assert_eq!(j_off.live_in(addr, 2), 0);
        assert_eq!(j_off.live_in_readonly(addr, 2), 0);
        assert_eq!(j_off.live_in(addr - 1, 2), 0);
        assert_eq!(j_off.live_in_readonly(addr - 1, 2), 0);

        drop(j_off);
        drop(j);
        // SAFETY: unmapping our own page after both `Jit` instances are dropped.
        unsafe {
            assert_eq!(libc::munmap(p, ps), 0);
        }
    }
}

/// `Config::stub_mat`: exhaustive direct tests of `stubs.materialize` against
/// `FlagState::rflags()`, checking all handled kinds x sizes x corner operands x 256 parities x
/// initial CF/DF, full guest GPR/XMM preservation (including R8-R15 for Heaven's Gate), and
/// fallback to `helper_materialize` for unhandled kinds/counts and when `HELPER_PROFILE` is on.
#[cfg(all(test, target_arch = "aarch64"))]
mod stub_materialize_tests {
    use super::*;
    use crate::flags::{
        ADC, ADD, DEC, FlagState, INC, LOGIC, MATERIALIZED, NZCV_OP, SAR, SBB, SHL, SHR, SUB,
        size_mask,
    };
    use crate::state::fl;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    static FALLBACK_HITS: AtomicU64 = AtomicU64::new(0);

    extern "C" fn counting_materialize(st: *mut CpuState, site: u64) -> u64 {
        FALLBACK_HITS.fetch_add(1, Relaxed);
        super::helper_materialize(st, site)
    }

    /// Build a one-shot trampoline that enters `stubs.enter` -> sets `T0 = counting_materialize`,
    /// `T1 = 0x55`, calls `stubs.materialize`, then exits cleanly through `stubs.exit` so every
    /// guest GPR (`GP[0..16]`), `XMM0..15`, and `FOP/FRES/FS1/FS2` is verified round-trip!
    fn make_runner() -> (CodeCache, Stubs, usize) {
        let mut cache = CodeCache::new(1 << 21);
        let s = super::build_stubs(
            &mut cache,
            false,
            0,
            false,
            false,
            false,
            false,
            false,
            false,
            0,
            false,
            false,
            false,
            false,
            false,
            FpMode::Plain,
            false,
            false,
            true,
            false,
        );
        let at = cache.cursor();
        let mut a = Asm::new();
        a.mov_imm(true, T0, counting_materialize as *const () as u64);
        a.mov_imm(true, T1, 0x55);
        let p = a.pos();
        a.bl_rel(s.materialize as i64 - (at + p) as i64);
        // Check T0 == 0 return contract: if T0 != 0, poison x17 = 0xdead.
        a.movz(true, 17, 0, 0);
        a.cmp_imm(true, T0, 0);
        let ok = a.bcond_fwd(Cond::Eq);
        a.movz(true, 17, 0xdead, 0);
        let here = a.pos();
        a.fix_bcond(ok, here);
        a.movz(true, 16, 0, 0);
        let p = a.pos();
        a.e(a64::b_word(at + p, s.exit));
        let placed = cache.push(&a.code);
        assert_eq!(placed, at);
        (cache, s, placed)
    }

    fn run_one(s: &Stubs, block: usize, flags: FlagState) -> (CpuState, u64) {
        let mut cpu = CpuState::new();
        for k in 0..16 {
            cpu.gpr[k] = 0x1111_2222_3333_4400u64 ^ (k as u64 * 0x0101_0101_0101_0101);
            cpu.xmm[k] = [
                0xa000_0000_0000_0000 | k as u64,
                0xb000_0000_0000_0000 | !(k as u64),
            ];
        }
        cpu.flags = flags;
        let orig_gpr = cpu.gpr;
        let orig_xmm = cpu.xmm;
        // SAFETY: `s.enter` has this C signature inside our live `CodeCache`.
        let enter: unsafe extern "C" fn(*mut CpuState, usize, usize, usize, usize) -> u64 =
            unsafe { std::mem::transmute(s.enter) };
        // SAFETY: `s.enter` and `block` live in `cache` with write windows closed; `cpu` is valid.
        let rc = unsafe { enter(&raw mut cpu, block, 0, 0, 0) };
        assert_eq!(rc, 0, "stub_materialize returned non-zero T0");
        assert_eq!(
            cpu.gpr, orig_gpr,
            "guest GPRs (incl. R8-R15) must be preserved"
        );
        assert_eq!(cpu.xmm, orig_xmm, "guest XMM0-15 must be preserved");
        assert_eq!(cpu.flags.op, MATERIALIZED, "FOP must become MATERIALIZED");
        assert_eq!(cpu.flags.res, flags.res, "FRES must be untouched");
        assert_eq!(cpu.flags.src1, flags.src1, "FS1 must be untouched");
        assert_eq!(cpu.flags.src2, flags.src2, "FS2 must be untouched");
        let r = cpu.flags.rflags;
        (cpu, r)
    }

    #[test]
    fn stub_materialize_matches_flag_state_exhaustively() {
        let (_cache, s, block) = make_runner();
        let before = FALLBACK_HITS.load(Relaxed);

        let corners32: &[u64] = &[
            0,
            1,
            2,
            0x0f,
            0x10,
            0x7f,
            0x80,
            0xff,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_ffff,
            0x1234_5678,
        ];
        let corners64: &[u64] = &[
            0,
            1,
            0x0f,
            0x10,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_ffff,
            0x7fff_ffff_ffff_ffff,
            0x8000_0000_0000_0000,
            0xffff_ffff_ffff_ffff,
        ];

        // 1. ADD, SUB, LOGIC, INC, DEC (32-bit and 64-bit) x corner operands x initial CF/DF
        for &init_rf in &[
            0x202u64,
            0x202 | fl::CF | fl::DF,
            0x202 | fl::ARITH | fl::DF,
        ] {
            for &(size, vals) in &[(4u64, corners32), (8u64, corners64)] {
                let m = size_mask(size);
                for &a in vals {
                    for &b in vals {
                        for &kind in &[ADD, SUB, LOGIC] {
                            let r = match kind {
                                ADD => a.wrapping_add(b) & m,
                                SUB => a.wrapping_sub(b) & m,
                                LOGIC => (a & b) & m,
                                _ => unreachable!(),
                            };
                            let mut f = FlagState::new();
                            f.rflags = init_rf;
                            f.set(kind, size, r, a, b);
                            let expected = f.rflags();
                            let (_, got) = run_one(&s, block, f);
                            assert_eq!(
                                got, expected,
                                "kind={kind} size={size} a={a:#x} b={b:#x} init={init_rf:#x}"
                            );
                        }
                    }
                    for &(kind, r) in &[(INC, a.wrapping_add(1) & m), (DEC, a.wrapping_sub(1) & m)]
                    {
                        let mut f = FlagState::new();
                        f.rflags = init_rf;
                        f.set(kind, size, r, a, 1);
                        let expected = f.rflags();
                        let (_, got) = run_one(&s, block, f);
                        assert_eq!(
                            got, expected,
                            "kind={kind} size={size} a={a:#x} init={init_rf:#x}"
                        );
                    }
                }
            }
        }

        // 2. All 256 low-byte parities via LOGIC32
        for byte in 0u64..256 {
            let mut f = FlagState::new();
            f.rflags = 0x202;
            f.set(LOGIC, 4, byte | 0xdead_0000, 0, 0);
            let expected = f.rflags();
            let (_, got) = run_one(&s, block, f);
            assert_eq!(got, expected, "parity byte={byte:#x}");
        }

        // 3. NZCV_OP (all 16 NZCV combos x AF 0/1 x PF 0/1)
        for nzcv in 0u64..16 {
            for af in [0u64, 0x10] {
                for res in [0u64, 1u64, 3u64] {
                    let f = FlagState {
                        op: NZCV_OP,
                        res,
                        src1: res ^ af,
                        src2: nzcv << 28,
                        rflags: 0x202 | fl::DF,
                    };
                    let expected = f.rflags();
                    let (_, got) = run_one(&s, block, f);
                    assert_eq!(got, expected, "NZCV={nzcv:#x} af={af:#x} res={res}");
                }
            }
        }

        // 4. SHL, SHR, SAR (32-bit and 64-bit, counts 1..=bits)
        for &(size, vals, counts) in &[
            (4u64, corners32, &[1u64, 2, 7, 15, 16, 31, 32][..]),
            (8u64, corners64, &[1u64, 2, 31, 32, 63, 64][..]),
        ] {
            let m = size_mask(size);
            for &a in vals {
                for &c in counts {
                    for &kind in &[SHL, SHR, SAR] {
                        let r = match kind {
                            SHL => {
                                if c >= size * 8 {
                                    0
                                } else {
                                    (a << c) & m
                                }
                            }
                            SHR => {
                                if c >= size * 8 {
                                    0
                                } else {
                                    (a & m) >> c
                                }
                            }
                            SAR => {
                                if size == 4 {
                                    ((a as u32 as i32).wrapping_shr(c.min(31) as u32) as u32) as u64
                                } else {
                                    ((a as i64).wrapping_shr(c.min(63) as u32)) as u64
                                }
                            }
                            _ => unreachable!(),
                        };
                        let mut f = FlagState::new();
                        f.rflags = 0x202 | fl::DF;
                        f.set(kind, size, r, a, c);
                        let expected = f.rflags();
                        let (_, got) = run_one(&s, block, f);
                        assert_eq!(
                            got, expected,
                            "shift kind={kind} size={size} a={a:#x} c={c}"
                        );
                    }
                }
            }
        }

        // 5. MATERIALIZED fast path
        let f_mat = FlagState {
            op: MATERIALIZED,
            res: 0x12,
            src1: 0x34,
            src2: 0x56,
            rflags: 0x202 | fl::CF | fl::OF | fl::DF,
        };
        let (_, got_mat) = run_one(&s, block, f_mat);
        assert_eq!(got_mat, f_mat.rflags);

        // Zero Rust fallback calls across all handled cases above!
        assert_eq!(
            FALLBACK_HITS.load(Relaxed),
            before,
            "fast-path cases must not call helper_materialize"
        );

        // 6. Unhandled kinds (8-bit ADD, 16-bit SUB, ADC, SBB, SHL count > bits) fall back cleanly.
        for f in [
            {
                let mut f = FlagState::new();
                f.rflags = 0x202;
                f.set(ADD, 1, 0x10, 0x0f, 1);
                f
            },
            {
                let mut f = FlagState::new();
                f.rflags = 0x202;
                f.set(SUB, 2, 0xffff, 0, 1);
                f
            },
            {
                let mut f = FlagState::new();
                f.rflags = 0x202;
                f.set(ADC, 4, 2, 1, 0);
                f
            },
            {
                let mut f = FlagState::new();
                f.rflags = 0x202;
                f.set(SBB, 4, 0xffff_ffff, 0, 0);
                f
            },
            {
                let mut f = FlagState::new();
                f.rflags = 0x202;
                f.set(SHL, 4, 0, 0xffff_ffff, 33);
                f
            },
        ] {
            let expected = f.rflags();
            let hits_before = FALLBACK_HITS.load(Relaxed);
            let (_, got) = run_one(&s, block, f);
            assert_eq!(got, expected, "fallback exactness for op={:#x}", f.op);
            assert_eq!(
                FALLBACK_HITS.load(Relaxed),
                hits_before + 1,
                "unhandled op={:#x} must fall back to helper_materialize",
                f.op
            );
        }

        // 7. HELPER_PROFILE = true routes even ADD32 through helper_materialize.
        let prev_prof = HELPER_PROFILE.swap(true, Relaxed);
        let hits_before = FALLBACK_HITS.load(Relaxed);
        let mut f = FlagState::new();
        f.rflags = 0x202;
        f.set(ADD, 4, 3, 1, 2);
        let expected = f.rflags();
        let (_, got) = run_one(&s, block, f);
        HELPER_PROFILE.store(prev_prof, Relaxed);
        assert_eq!(got, expected);
        assert_eq!(
            FALLBACK_HITS.load(Relaxed),
            hits_before + 1,
            "HELPER_PROFILE=true must delegate ADD32 to helper_materialize"
        );
    }
}
