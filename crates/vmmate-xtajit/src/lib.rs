//! `xtajit64.so`: the unix library of VMMate's `xtajit64.dll` (Wine's x86-64 emulator interface
//! for ARM64EC processes). The PE side (`pe/xtajit64.c`, ARM64EC) owns the Windows-facing exports
//! and the register transitions between x86-64 and ARM64EC code; this library owns the emulator
//! (`vmmate_x86`): one [`XtThread`] per guest thread with its `CpuState` and JIT.
//!
//! Calls from the PE side:
//! - `__wine_unix_call_funcs` (Wine's unix-call table, [`FUNCS`]): process/thread init and term,
//!   plus `run` for the conservative mode where all emulation happens inside a unix call;
//! - direct calls (default): `unix_process_init` hands the PE side the addresses of
//!   [`xt_run`], [`xt_get_context`], [`xt_set_context`], [`xt_flush`]; the PE side calls them
//!   through a 3-instruction trampoline (not through the ARM64EC indirect-call checker, which
//!   would treat unix code as x86-64). Same address space and ISA, Apple vs. Windows calling
//!   conventions agree for pointer arguments; x18 is untouched by Apple-ABI code.
//!
//! Exits back to the PE side are [`XT_NATIVE`] (guest control reached ARM64EC code: a call
//! through an entry thunk or a return into an exit thunk) and [`XT_FAULT`] (raise a Windows
//! exception at `cpu.rip` with [`XtThread::exit_arg`] as the NTSTATUS).
//!
//! Written for VMMate (no Wine code; the interface follows Wine 11's `xtajit64.spec`,
//! `signal_arm64ec.c` and Microsoft's ARM64EC ABI documentation).

mod guest;
mod guestdump;
mod lsus;
#[cfg(feature = "memstats")]
pub mod memstats;
pub mod ncrt;
pub mod ndll;
pub mod nfloat;
pub mod nheap;
pub mod nini;
pub mod nkbase;
pub mod nnls;
pub mod nwcs;
#[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
mod pgodump;
mod suspend;
mod wow;

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use vmmate_x86::btcpu::{AMD64_CONTEXT_SIZE, context_from_arm64ec, context_to_amd64};
use vmmate_x86::jit::{Config, SharedJit, Tso, fault};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, interp, mem};

/// Guest reached ARM64EC code at `cpu.rip`.
pub const XT_NATIVE: u64 = 1;
/// Raise `exit_arg` (NTSTATUS) at `cpu.rip`; access details in `cpu.fault_addr/fault_info`.
pub const XT_FAULT: u64 = 2;
/// Drain the cross-process work list ([`suspend::cross_note`]), then run again from `cpu.rip`.
pub const XT_YIELD: u64 = 3;

const STATUS_ACCESS_VIOLATION: u64 = 0xc000_0005;
const STATUS_ILLEGAL_INSTRUCTION: u64 = 0xc000_001d;
const STATUS_INTEGER_DIVIDE_BY_ZERO: u64 = 0xc000_0094;
const STATUS_INTEGER_OVERFLOW: u64 = 0xc000_0095;
const STATUS_ARRAY_BOUNDS_EXCEEDED: u64 = 0xc000_008c;
const STATUS_ASSERTION_FAILURE: u64 = 0xc000_0420;
const STATUS_BREAKPOINT: u64 = 0x8000_0003;
const STATUS_SINGLE_STEP: u64 = 0x8000_0004;
const STATUS_PRIVILEGED_INSTRUCTION: u64 = 0xc000_0096;
const STATUS_EMULATION_SYSCALL: u64 = 0x4000_0039;
const STATUS_STACK_BUFFER_OVERRUN: u64 = 0xc000_0409;

/// Counters (`VMMATE_X86_STATS=1` prints them at thread exit).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct Counters {
    /// `xt_run` calls (= transitions from native into emulated code).
    pub runs: u64,
    /// Exits to native code (calls through entry thunks + returns into exit thunks).
    pub native_exits: u64,
    pub faults: u64,
    pub kusd_redirects: u64,
    pub flushes: u64,
    /// With `VMMATE_X86_STATS`: ns inside `xt_run` (emulated code + emulator) and outside it
    /// (native code, transitions), and the last exit's timestamp.
    pub ns_emulated: u64,
    pub ns_native: u64,
    pub last_exit: u64,
}

/// Per guest thread. `#[repr(C)]`: the PE side's asm addresses `cpu` (offset 0) and the
/// fields after it (`pe/xtajit_abi.h`; `abi_offsets` test keeps them equal).
#[repr(C)]
pub struct XtThread {
    pub cpu: CpuState,
    pub exit: u64,
    pub exit_arg: u64,
    /// Top of the emulator stack (set by the PE side; host stack of run loops).
    pub emu_stack: u64,
    pub teb: u64,
    pub counters: Counters,
    emu: *mut Emulator,
    /// i386: the CONTEXT whose floating-point parts match the FPU state with this key (set
    /// when they were last written or loaded in full; `xt86_get_context` then skips them).
    pub fp_sync: (u64, vmmate_x86::btcpu::Fp32Key),
    /// i386: this thread's native-heap fast block (nheap, native-dlls.md 4.3) for the JIT's
    /// inline malloc/free paths, at [`NDLL_HFB_OFF`] from the state pointer (`cpu` is at
    /// offset 0); 0 until the thread first uses the native heap, or with
    /// `VMMATE_X86_NDLL_HEAP_T0=0`. Not part of the PE side's ABI (after its fields).
    pub ndll_hfb: u64,
    /// The cross-process generation this thread last drained at ([`suspend::cross_note`]).
    pub cross_seen: u64,
    /// Not run yet: its first run looks for code another process changed before it existed
    /// (the threads that were told may all sit in native code).
    pub fresh: bool,
    /// x64: the guest state was just loaded from a CONTEXT ([`xt_set_context`]), so the next
    /// [`xt_run`] keeps its MXCSR instead of taking the flags from FPSR.
    pub fp_ctx: bool,
    /// Set by a suspension's delivery when a SetThreadContext changed the guest state
    /// ([`xt_serve`] reports it).
    pub ctx_changed: bool,
    /// x64: an #MF was raised and no CONTEXT has been loaded since; the next [`xt_set_context`]
    /// clears the x87 exception the handler continued from ([`context_from_arm64ec`]). Never set
    /// for 32-bit code: WoW64 resumes from its own i386 context.
    pub mf_raised: bool,
    /// X87-CTX: the cookies of the x87 environments this thread handed to exception handlers
    /// ([`xt_x87_ctx_fill`], [`xt_x87_ctx_load`]).
    pub x87_ctx: X87Ctx,
    /// The host (Mach) thread running this guest thread (`guestdump`).
    pub mach: u32,
    /// The emulator's debug registers of this thread ([`Emulator::debug_cell`]): context loads
    /// and stores go through this handle, not through `emu`, which the run loop borrows
    /// mutably while a suspension's delivery (at a safe point) loads a context.
    pub dbg: std::sync::Arc<vmmate_x86::state::DebugCell>,
    /// Boundary counters: the address of this thread's x64 -> ARM64EC counter, which the JIT's
    /// `ec_call` stub bumps ([`EC_CELL_OFF`], `VMMATE_BOUNDARY_STATS=1`; 0 when off).
    pub ec_cell: u64,
    /// In-process SuspendThread (lsus.rs): this thread's registry slot + 1, 0 for none.
    pub lsus_slot: u32,
    /// Per-call state of this thread's native calls ([`ndll::ThreadHot`]).
    pub ndll: ndll::ThreadHot,
    /// A safe point saw a cross-process drain due ([`suspend::take_yield`]): the run loop's
    /// next boundary exit returns [`XT_YIELD`]. Set by suspend's safe_point/cross_point, called
    /// from generated code inside `emu.run`, through the thread's raw state pointer while
    /// run_inner holds `&mut XtThread` (as they write the pending byte; same thread, no
    /// concurrent access).
    pub yield_due: bool,
    /// i386: the ExtendedRegisters bytes of [`XtThread::fp_sync`]'s CONTEXT as they were last
    /// written or loaded in full (WOW-FPKEEP: `wow::xt86_set_context` skips the floating-point
    /// load when the CONTEXT still holds them and the state still has the key).
    pub fp_img: [u8; 512],
}

/// Offset of [`XtThread::ec_cell`] from the guest state pointer the JIT holds.
pub const EC_CELL_OFF: usize = std::mem::offset_of!(XtThread, ec_cell);
// the stub loads it with an unsigned scaled LDR offset
const _: () = assert!(EC_CELL_OFF.is_multiple_of(8) && EC_CELL_OFF < 32768);

/// Where the `ec_call` stub counts for a thread that got no row of its own (the shared
/// overflow row needs atomic adds, which the stub does not do): a discarded count.
static EC_SPARE: AtomicU64 = AtomicU64::new(0);

/// This thread's `ec_cell` (boundary counters on), else 0.
pub(crate) fn ec_cell() -> u64 {
    if !vmmate_bstats::enabled() {
        return 0;
    }
    vmmate_bstats::unix::row()
        .cell(vmmate_bstats::col::X64EC)
        .map_or(&EC_SPARE as *const AtomicU64 as u64, |p| p as u64)
}

/// Offset of [`XtThread::ndll_hfb`] from the guest state pointer the JIT holds.
pub const NDLL_HFB_OFF: usize = std::mem::offset_of!(XtThread, ndll_hfb);

pub mod abi {
    pub const CPU: usize = 0;
    pub const EXIT: usize = 976;
    pub const EXIT_ARG: usize = 984;
    pub const EMU_STACK: usize = 992;
    pub const TEB: usize = 1000;
    pub const COUNTERS: usize = 1008;
}

const _: () = {
    assert!(std::mem::size_of::<CpuState>() == abi::EXIT);
    assert!(std::mem::offset_of!(XtThread, exit) == abi::EXIT);
    assert!(std::mem::offset_of!(XtThread, exit_arg) == abi::EXIT_ARG);
    assert!(std::mem::offset_of!(XtThread, emu_stack) == abi::EMU_STACK);
    assert!(std::mem::offset_of!(XtThread, teb) == abi::TEB);
    assert!(std::mem::offset_of!(XtThread, counters) == abi::COUNTERS);
};

/// Process-wide settings (from `unix_process_init` and the environment).
struct Proc {
    ec_bitmap: AtomicU64,
    resolver: AtomicU64,
    x64_ret: AtomicU64,
    cfg: Mutex<Option<Config>>,
    stats: AtomicBool,
    threads: Mutex<Vec<usize>>,
}

static PROC: Proc = Proc {
    ec_bitmap: AtomicU64::new(0),
    resolver: AtomicU64::new(0),
    x64_ret: AtomicU64::new(0),
    cfg: Mutex::new(None),
    stats: AtomicBool::new(false),
    threads: Mutex::new(Vec::new()),
};

/// Run `f` on the registered guest threads with the list held (none ends meanwhile).
fn with_threads(f: &mut dyn FnMut(&[usize])) {
    let g = PROC.threads.lock().unwrap_or_else(|e| e.into_inner());
    f(&g)
}

/// The process's translation cache, created by the first thread (whose hardware-TSO switch
/// decides the code generation for all).
static JIT: std::sync::OnceLock<std::sync::Arc<SharedJit>> = std::sync::OnceLock::new();

/// The x64 translator's configuration, from the `VMMATE_X86_*` switches, as [`process_jit`]
/// builds it before the hardware-TSO fallback (also the xlatecost example's).
#[doc(hidden)]
pub fn x64_config() -> Config {
    let mut cfg = PROC.cfg.lock().unwrap().unwrap_or_else(config_from_env);
    // OPT-X64 Slice 1: x64 units are opt-in (unit64_cap); when enabled, they run with
    // FLAGS2 inside units and the back-edge heat gate (i386 keeps units on with
    // unit_flags2=false, unit_heat=0 via config_from_env).
    cfg.unit_cap = unit64_cap(cfg.unit_cap, |n| std::env::var(n).ok());
    cfg.unit_flags2 = on_unless_0("VMMATE_X86_UNIT_FLAGS2");
    cfg.unit_heat = unit_heat_from(std::env::var("VMMATE_X86_UNIT_HEAT").ok().as_deref());
    // CALLINL big leaves: 136 on x64 unless VMMATE_X86_CALLINL_BIG sets another cap
    // (0 off); i386 keeps 0 when unset (smc::read_only_unwritten over PE images is validated on
    // x64 only), and post-Inl::Ret tail continuation applies to x64 only.
    cfg.call_inline_big = call_inline_big(
        std::env::var("VMMATE_X86_CALLINL_BIG").ok().as_deref(),
        vmmate_x86::jit::CALL_INLINE_BIG,
    );
    cfg.call_inline_tail = on_unless_0("VMMATE_X86_CALLINL_TAIL");
    // OPT-X64 Item 3(a,d): keep VPMADDUBSW multiplier halves across non-clobbering ops
    // and enable 256-bit ldp/stp q + static align32 on x64 (i386 stays false via config_from_env).
    cfg.maddubs_keep_wide = on_unless_0("VMMATE_X86_MADDKEEP_WIDE");
    cfg.avx2_fast = on_unless_0("VMMATE_X86_AVX2_FAST");
    // OPT-X64 Item 5: register-only Stubs::save_cf for DEC/INC CF saves and inline
    // SHR materialization; x64 on unless =0 (i386 off via config_from_env).
    cfg.save_cf_stub = on_unless_0("VMMATE_X86_SAVECF_STUB");
    // OPT-OCTANE-FLAGS S-1 for x64 code: on unless =0 (i386 stays
    // opt-in via config_from_env =1)
    cfg.jcc_sink = on_unless_0("VMMATE_X86_JCC_SINK");
    cfg.v8_codegen = on_unless_0("VMMATE_X86_V8_CODEGEN");
    cfg.lock_spin = lock_spin(|n| std::env::var(n).ok());
    cfg
}

#[doc(hidden)]
pub use wow::i386_config;

fn process_jit() -> std::sync::Arc<SharedJit> {
    JIT.get_or_init(|| {
        let mut cfg = x64_config();
        let asked = cfg.tso;
        if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
            cfg.tso = Tso::Rcpc;
        }
        // FPCR.FZ and AFPCR in the mode guest threads run in (Apple's x86-64 compatibility mode
        // on M2: FZ inert, AFPCR carries DAZ and FTZ): this thread is in it now
        let (inert, afp) = vmmate_x86::jit::probe_fp_host();
        cfg.afpcr = afp;
        if inert {
            cfg.afp = false;
        }
        nan_hw_env(&mut cfg);
        if inert && !afp {
            eprintln!(
                "vmmate-x86: afpcr unavailable: FPCR.FZ is inert on this thread; MXCSR FTZ/DAZ fall back to FPCR.IDE traps"
            );
        }
        let fz = if inert { "inert" } else { "flushes" };
        // What this process runs with, once per process (benchmark harnesses
        // record it per run instead of assuming it)
        // SAFETY: plain libc calls.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        // SAFETY: dlsym of a NUL-terminated name.
        let compat = unsafe {
            !libc::dlsym(libc::RTLD_DEFAULT, c"thread_set_x86_64_compat".as_ptr()).is_null()
        };
        let flagm = vmmate_x86::jit::has_flagm();
        eprintln!(
            "vmmate-x86: process config: pid {} tso {:?} (asked {:?}, VMMATE_X86_TSO {}) page size {} (VMMATE_PAGE_4K {}) thread_set_x86_64_compat {} nzcv_carrier {} (VMMATE_X86_NZCV_CARRIER {}, FlagM {}, {}) repchunk {} repbulk {} fpcr.fz {} afpcr {} afp {} carrier_rec {} (VMMATE_X86_CARRIER_REC {}) exact_nan {} mmxv {} mmxwb {} unit {} unit_f2 {} unit_heat {}",
            std::process::id(),
            cfg.tso,
            asked,
            std::env::var("VMMATE_X86_TSO").unwrap_or_else(|_| "auto".into()),
            page,
            std::env::var("VMMATE_PAGE_4K").unwrap_or_else(|_| "unset".into()),
            if compat { "present" } else { "missing" },
            if cfg.nzcv_carrier && flagm { "on" } else { "off" },
            std::env::var("VMMATE_X86_NZCV_CARRIER").unwrap_or_else(|_| "unset".into()),
            if flagm { "yes" } else { "no" },
            nzcv_carrier_env(false).1,
            cfg.rep_chunk,
            cfg.rep_bulk,
            fz,
            if afp { "on" } else { "off" },
            vmmate_x86::jit::host_afp(),
            if cfg.carrier_rec && cfg.nzcv_carrier && flagm { "on" } else { "off" },
            std::env::var("VMMATE_X86_CARRIER_REC").unwrap_or_else(|_| "unset".into()),
            cfg.exact_nan,
            if cfg.mmxv { "on" } else { "off" },
            if cfg.mmxwb { "on" } else { "off" },
            cfg.unit_cap,
            if cfg.unit_flags2 { "on" } else { "off" },
            cfg.unit_heat,
        );
        if std::env::var_os("VMMATE_X86_NANPROBE").is_some_and(|v| v == "1") {
            vmmate_x86::jit::nanprobe::report(&format!("x64 tso {:?}", cfg.tso));
        }
        vmmate_x86::jit::BIND_PENDING.store(
            ndll::pending as extern "C" fn() -> bool as usize,
            Ordering::Release,
        );
        let shared = SharedJit::new(cfg);
        {
            let mut j = shared.lock();
            j.set_native_check(std::sync::Arc::new(is_ec));
            j.set_x64_ret(PROC.x64_ret.load(Ordering::Relaxed));
            j.set_unit_hot(true);
            j.set_tc_tierup(std::env::var("VMMATE_X86_TC_TIERUP").as_deref() != Ok("0"));
            j.set_unit_t2_stop(std::env::var("VMMATE_X86_UNIT_T2STOP").as_deref() != Ok("0"));
            j.set_stage_miss(vmmate_x86::jit::stage::mode_from(
                std::env::var("VMMATE_X86_STAGE_MISS").ok().as_deref(),
            ));
            if cfg.inline_ec {
                j.set_ec_bitmap(PROC.ec_bitmap.load(Ordering::Relaxed));
                let r = PROC.resolver.load(Ordering::Relaxed);
                if r != 0 {
                    // SAFETY: the PE side's xt_resolve_x64 (C ABI: x0 in/out).
                    j.set_x64_resolver(unsafe {
                        std::mem::transmute::<u64, unsafe extern "C" fn(u64) -> u64>(r)
                    });
                }
            }
        }
        vmmate_x86::jit::profile::set_wall_jit(&shared);
        if let Some(ms) = stale_scan_ms() {
            vmmate_x86::jit::stalescan::start(shared.clone(), ms);
        }
        shared
    })
    .clone()
}

/// `VMMATE_X86_STALE_SCAN=<ms>`: the period of the stale scan (diagnostic).
fn stale_scan_ms() -> Option<u64> {
    std::env::var("VMMATE_X86_STALE_SCAN")
        .ok()?
        .parse()
        .ok()
        .filter(|&ms: &u64| ms > 0)
}

/// Is `a` ARM64EC code? (PEB->EcCodeBitMap: one bit per 4 KiB page, readable for the whole
/// user address range.)
fn is_ec(a: u64) -> bool {
    let map = PROC.ec_bitmap.load(Ordering::Relaxed);
    if map == 0 || a >> 47 != 0 {
        return false;
    }
    let page = a >> 12;
    // SAFETY: Wine commits the bitmap read-only for the whole address range.
    unsafe { (*((map + (page >> 6) * 8) as *const u64) >> (page & 63)) & 1 != 0 }
}

/// `VMMATE_X86_NATIVE_FPCR=1` (jit::Config::native_fpcr, audit A2): an x64 guest's MXCSR
/// controls follow what native ARM64EC code does to FPCR's RMode, FZ and FZ16 (RC, FTZ and
/// DAZ by Wine's mapping), on inline calls (the JIT's resume stub) and through the dispatcher
/// ([`xt_run`]). On by default since the all-on x86 lane (allon-x86: the rig tests pass on an
/// Apple core, the fast path's MRS FPCR costs under a nanosecond); `=0` is the kill switch.
fn native_fpcr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on_unless_0("VMMATE_X86_NATIVE_FPCR"))
}

/// `VMMATE_X86_SPINWAIT` (jit::Config::spinwait; on unless `0`,
/// docs/release/all-on-switches.md), with the helper's thresholds from
/// `VMMATE_X86_SPINWAIT_US` (spin before backing off, default 50) and
/// `VMMATE_X86_SPINWAIT_SLEEP_US` (each back-off's sleep, default 20; 0 yields instead);
/// `VMMATE_X86_SPINWAIT_LOG=1` logs each poll loop found. SPIN-PARK: the spin phase
/// waits in WFE and back-offs sleep on a precise timer unless `VMMATE_SPIN_PARK` is `0` or
/// `yield` (`spinwait::SPIN_PARK`).
fn spinwait_from_env() -> bool {
    use vmmate_x86::jit::spinwait;
    spinwait::SPIN_PARK.store(
        spinwait::spin_park_from(std::env::var("VMMATE_SPIN_PARK").ok().as_deref()),
        std::sync::atomic::Ordering::Relaxed,
    );
    spinwait::set_params(spinwait::params_from(
        std::env::var("VMMATE_X86_SPINWAIT_US").ok().as_deref(),
        std::env::var("VMMATE_X86_SPINWAIT_SLEEP_US")
            .ok()
            .as_deref(),
    ));
    spinwait::LOG.store(
        std::env::var("VMMATE_X86_SPINWAIT_LOG").as_deref() == Ok("1"),
        std::sync::atomic::Ordering::Relaxed,
    );
    on_unless_0("VMMATE_X86_SPINWAIT")
}

/// A switch on by default since the all-on build (docs/release/all-on-switches.md): on unless
/// the variable `name` is exactly `0`, its kill switch.
/// `VMMATE_X86_X87_STATIC` as (`x87_static`, `x87_static_arith`): both on unless exactly `0`
/// (off) or `1` (step 1 alone, no arithmetic after a store).
fn x87_static_from(v: Option<&str>) -> (bool, bool) {
    match v {
        Some("0") => (false, false),
        Some("1") => (true, false),
        _ => (true, true),
    }
}

/// `name` parsed as a number in `range` (None: unset, not a number or outside it).
fn env_in(name: &str, range: std::ops::RangeInclusive<u32>) -> Option<u32> {
    parse_in(std::env::var(name).ok().as_deref(), range)
}

fn parse_in(v: Option<&str>, range: std::ops::RangeInclusive<u32>) -> Option<u32> {
    v.and_then(|v| v.parse().ok()).filter(|n| range.contains(n))
}

fn on_unless_0(name: &str) -> bool {
    on_value(std::env::var(name).ok().as_deref())
}

/// NZCV-CARRIER's default per guest (ledger 3 Dec: x64 measured -3.5-6 % on 7z/x264, i386's adc
/// chains gain): (on, where it came from).
fn nzcv_carrier_from(v: Option<&str>, i386: bool) -> (bool, &'static str) {
    match v {
        Some(v) => (on_value(Some(v)), "env"),
        None if i386 => (true, "default i386"),
        None => (false, "default x64"),
    }
}

pub(crate) fn nzcv_carrier_env(i386: bool) -> (bool, &'static str) {
    nzcv_carrier_from(
        std::env::var("VMMATE_X86_NZCV_CARRIER").ok().as_deref(),
        i386,
    )
}

/// VMMATE_X86_NAN_HW: under hardware TSO every
/// thread that runs the process's code is in the x86-64 compatibility mode, whose float unit
/// gives x86's NaN results (the quiet first operand of two, the negative indefinite; nanprobe:
/// every case under FPCR.DN = 0, which generated code never sets), so no exact-NaN checks. A
/// later thread that cannot enter the mode never runs them: it aborts (tso_refused). `on`
/// false (=0) keeps the checks. Not under Config::afp: the mode with FPCR.AH = 1 (M4 and
/// later) was never probed, and a nanprobe run on an M4 with VMMATE_X86_AFP=1 is what would
/// lift this.
fn nan_hw(cfg: &mut Config, on: bool) {
    if on && cfg.tso == Tso::Hardware && !cfg.afp {
        cfg.exact_nan = false;
    }
}

/// [`nan_hw`] from VMMATE_X86_NAN_HW, after the TSO decision: both processes' and the
/// examples' that price the processes' code (xlatecost, gapbench, hotwords).
#[doc(hidden)]
pub fn nan_hw_env(cfg: &mut Config) {
    nan_hw(cfg, on_unless_0("VMMATE_X86_NAN_HW"));
}

fn on_value(v: Option<&str>) -> bool {
    v != Some("0")
}

/// `VMMATE_X86_FP_EXCEPTIONS` (jit::Config::fp_exceptions, audit D4): `unmasked SSE and x87
/// exceptions are delivered as #XM and #MF, by hardware traps where the host keeps the enables;
/// `interp` does it in the interpreter on every host. On by default; exactly `0` turns it off,
/// `interp` uses the interpreter.
fn fp_exceptions() -> vmmate_x86::fpx::Switch {
    static ON: std::sync::OnceLock<vmmate_x86::fpx::Switch> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_x86::fpx::Switch::from_env(std::env::var("VMMATE_X86_FP_EXCEPTIONS").ok().as_deref())
    })
}

/// Split locked operations a second that may stop the other emulated threads
/// (`mem::set_split_stop_rate`): `VMMATE_X86_SPLIT_LOCK_RATE`, else
/// [`SPLIT_STOP_RATE`]. `0`: none stops.
fn split_stop_rate() -> u32 {
    std::env::var("VMMATE_X86_SPLIT_LOCK_RATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SPLIT_STOP_RATE)
}

/// [`split_stop_rate`]'s default: at about 53 us a stop, at most about 0.5 % of a second.
const SPLIT_STOP_RATE: u32 = 100;

/// The TIER3 stage 1 switches (docs/designs/x86-tier3.md) from `get`, the environment in
/// [`config_from_env`]: [`vmmate_x86::jit::func_from`] over `X86_FUNC`, `_STATEMAP`, `_FLAGS2`,
/// `_YWB` and `_UNIT` (via `vmmate_switches`),
/// each on when its own variable is unset (WP-A, WP-B, WP-C and WP-E ship default ON): STATEMAP=0
/// or the umbrella FUNC=0 turns STATEMAP off, and with it FLAGS2 and YWB, which need it;
/// FLAGS2=0, YWB=0 and UNIT=0 kill only their own. An unset UNIT reads as `1`
/// ([`vmmate_x86::jit::UNIT_CAP_DEFAULT`]); a set value other than `1` or `1,<n>` stays off, as
/// before. `Config::default()`, the tests' baseline, keeps all four off.
fn func_switches(get: impl Fn(&str) -> Option<String>) -> vmmate_x86::jit::FuncSwitches {
    let func = vmmate_switches::X86_FUNC.value_kill_in(&get);
    let statemap = vmmate_switches::X86_STATEMAP.value_kill_in(&get);
    let flags2 = vmmate_switches::X86_FLAGS2.value_kill_in(&get);
    let ywb = vmmate_switches::X86_YWB.value_kill_in(&get);
    let unit = vmmate_switches::X86_UNIT.value_kill_in(&get);
    vmmate_x86::jit::func_from(
        func.as_deref(),
        statemap.as_deref().or(Some("1")),
        flags2.as_deref().or(Some("1")),
        // (TIER3 WP-C: YWB on in the engine unless it, STATEMAP or FUNC says 0)
        ywb.as_deref().or(Some("1")),
        // (TIER3 WP-E: UNIT on at its default cap unless it or FUNC says 0)
        unit.as_deref().or(Some("1")),
    )
}

/// With units on, large programs started 1.5 to 2 times slower on engine 148 (Paint.NET, Firefox,
/// VS Code, 27 Dec), so x64 units are opt-in (`VMMATE_X86_UNIT=1`) until their start-up cost is
/// fixed; i386 keeps them.
fn unit64_cap(cap: u32, get: impl Fn(&str) -> Option<String>) -> u32 {
    if vmmate_switches::X86_UNIT.value_kill_in(&get).is_none()
        && vmmate_switches::X86_FUNC.value_kill_in(&get).as_deref() != Some("1")
    {
        0
    } else {
        cap
    }
}

/// `VMMATE_X86_UNIT_HEAT` (OPT-X64 Slice 1): x64 hot-entry unit back-edge heat
/// threshold (`0` = immediate as on i386; unset or invalid = `UNIT_HEAT_DEFAULT` = 16; clamped to
/// `0..=4096`).
fn unit_heat_from(v: Option<&str>) -> u16 {
    match v.map(str::trim) {
        Some("0") => 0,
        Some(s) => s
            .parse::<u16>()
            .ok()
            .filter(|&n| n <= 4096)
            .unwrap_or(vmmate_x86::jit::UNIT_HEAT_DEFAULT),
        None => vmmate_x86::jit::UNIT_HEAT_DEFAULT,
    }
}

/// [`Config::lock_spin`]: 0 (std's mutex) unless `VMMATE_X86_UNFAIR=1` asks for the unfair
/// translation lock, with 128 spins or `VMMATE_X86_LOCK_SPIN=<n>` (the pthread
/// mutex's contended unlock showed in a game thread's samples). Off until an
/// engine A/B shows the gain (decided 20 Nov).
fn lock_spin(get: impl Fn(&str) -> Option<String>) -> u32 {
    if get("VMMATE_X86_UNFAIR").as_deref() != Some("1") {
        return 0;
    }
    get("VMMATE_X86_LOCK_SPIN")
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(128)
}

fn config_from_env() -> Config {
    // F2XM1/FYL2X in double-double, rounded to 64 bits (docs/designs/x86-x87-fast.md)
    vmmate_x86::x87::X87_TRANS80.store(
        std::env::var("VMMATE_X86_X87_TRANS80").as_deref() == Ok("1"),
        Ordering::Relaxed,
    );
    let tso = match std::env::var("VMMATE_X86_TSO").as_deref() {
        Ok("none") => Tso::None,
        Ok("acqrel") => Tso::AcqRel,
        Ok("fence") => Tso::Fence,
        Ok("rcpc") => Tso::Rcpc,
        // default "auto": hardware TSO when the process may switch it on (decided per thread in
        // unix_thread_init), else RCpc
        _ => Tso::Hardware,
    };
    let func = func_switches(|n| std::env::var(n).ok());
    Config {
        tso,
        exact_nan: std::env::var("VMMATE_X86_EXACT_NAN").as_deref() != Ok("0"),
        // one NaN check per run of float operations (x86-emulator.md 10.38)
        nan_defer: std::env::var("VMMATE_X86_NAN_DEFER").as_deref() != Ok("0"),
        // safe-point checks only where loops pass (x86-emulator.md 10.38)
        back_edge_checks: std::env::var("VMMATE_X86_ENTRY_CHECKS").as_deref() != Ok("all"),
        exact_de: std::env::var("VMMATE_X86_EXACT_DE").as_deref() == Ok("1"),
        x87_fz_fast: std::env::var("VMMATE_X86_X87_FZ").as_deref() == Ok("fast"),
        // x87 state carried in registers between adjacent fast paths (x86-emulator.md 10.43)
        x87_carry: on_unless_0("VMMATE_X86_X87_CARRY"),
        // the PE/C1 work of an inexact x87 op skipped once PE is set (x86-emulator.md 10.44)
        x87_pe_sticky: on_unless_0("VMMATE_X86_X87_PE_STICKY"),
        // x87 stack values in v24..v31 within a carried run (x86-emulator.md 10.44)
        x87_vcache: on_unless_0("VMMATE_X86_X87_VCACHE"),
        // x87 special-operand screens checked once per run (x86-emulator.md 10.45)
        x87_screen_run: on_unless_0("VMMATE_X86_X87_SCREEN_RUN"),
        // x87 runs in doubles under 24/53-bit precision, checked once (docs/designs/x86-x87-f64.md);
        // on unless =0, with X87_RANGE (alone it cost Heaven 0.74)
        x87_f64: on_unless_0("VMMATE_X86_X87_F64"),
        // x87 under 64-bit precision as doubles, not exact (docs/designs/x86-x87-fast.md; the
        // product decision, off unless =1)
        x87_reduced: std::env::var("VMMATE_X86_X87_REDUCED").as_deref() == Ok("1"),
        // x87 double runs under 64-bit precision, exactly (docs/designs/x86-x87-fast.md)
        x87_pc64: std::env::var("VMMATE_X86_X87_PC64").as_deref() == Ok("1"),
        // x87 arithmetic on kept 80-bit operands in line, exactly (docs/designs/x86-x87-fast.md)
        x87_kept: std::env::var("VMMATE_X86_X87_KEPT").as_deref() == Ok("1"),
        // x87 double runs without FPSR, by an exponent window proved at translation time
        // (docs/designs/x86-x87-fast.md); acts only inside VMMATE_X86_X87_F64's runs; on
        // unless =0
        x87_range: on_unless_0("VMMATE_X86_X87_RANGE"),
        // X87-STATIC (docs/designs/x86-x87-static.md): on with arithmetic after stores (=2, step
        // 2's S1 and long runs) unless =0 (XS2 Heaven ABBA fps 1.030); =1 step 1 alone
        x87_static: x87_static_from(std::env::var("VMMATE_X86_X87_STATIC").ok().as_deref()).0,
        x87_static_arith: x87_static_from(std::env::var("VMMATE_X86_X87_STATIC").ok().as_deref()).1,
        // X87-PEROP: short runs (pop chains, FCOM + FNSTSW tails) with X87_STATIC; on
        // unless =0
        x87_short: on_unless_0("VMMATE_X86_X87_SHORT"),
        // X87-G1: integer instructions (MOV, LEA, ALU, PUSH/POP, plain loads and
        // stores) inside x87 runs with X87_STATIC=2; on unless =0
        x87_g1: on_unless_0("VMMATE_X86_X87_G1"),
        // X87-NEON part A: FNSTSW and side-exit Jccs inside x87 runs with G1; on unless
        // =0
        x87_neon: on_unless_0("VMMATE_X86_X87_NEON"),
        // ... and its side-exit Jccs (regions only), off unless =1 until a region test runs them
        x87_neon_jcc: std::env::var("VMMATE_X86_X87_NEON_JCC").as_deref() == Ok("1"),
        // X87-NEON part E: certified x87 runs under the guest's FPCR, no zone switch;
        // on unless =0
        x87_neon_zone: on_unless_0("VMMATE_X86_X87_NEON_ZONE"),
        // X87-NEON part D1: FCOMI/FUCOMI(P) flags in NZCV for the Jcc after them, and
        // as run forms; on unless =0
        x87_neon_fcomi: on_unless_0("VMMATE_X86_X87_NEON_FCOMI"),
        // x87 moves outside runs open no FPCR zone; on unless =0
        x87_fpcr_free: on_unless_0("VMMATE_X86_X87_FPCRFREE"),
        // One result-window test per x87 arithmetic fast path; on unless =0
        x87_window: on_unless_0("VMMATE_X86_X87_WINDOW"),
        // SSE data accesses plain, ordered by the RCpc scalar synchronization around them
        // (docs/designs/x86-emulator.md 6.5); VMMATE_X86_TSO_VEC=ordered for LDAPUR/STLUR pairs.
        vec_plain: std::env::var("VMMATE_X86_TSO_VEC").as_deref() != Ok("ordered"),
        // ARM64EC code entered inline from generated code (VMMATE_X86_INLINE_EC=0: through the
        // dispatcher and the PE run loop, phase 2's path)
        inline_ec: std::env::var("VMMATE_X86_INLINE_EC").as_deref() != Ok("0"),
        // resume restores the popped return address's slot (jit::Config::ec_ret_slot)
        ec_ret_slot: on_unless_0("VMMATE_X86_EC_RET_SLOT"),
        // MXCSR's controls follow FPCR across native code (audit A2)
        native_fpcr: native_fpcr(),
        // unmasked SSE and x87 exceptions are delivered (audit D4)
        fp_exceptions: fp_exceptions(),
        // debugging: record block entries, printed with each fault under VMMATE_X86_TRACE
        trace_blocks: std::env::var_os("VMMATE_X86_TRACE_BLOCKS").is_some(),
        interp_only: std::env::var_os("VMMATE_X86_INTERP_ONLY").is_some(),
        // coverage (scripts/x86-coverage.py): a per-block executed-instruction count
        count_insns: std::env::var("VMMATE_X86_COUNT_INSNS").as_deref() == Ok("1")
            || std::env::var("VMMATE_X86_HELPER_PROFILE").is_ok_and(|v| v.contains('/')),
        // diagnostic: what ends each x87 group, per block head
        x87_splits: std::env::var("VMMATE_X86_X87_SPLITS").as_deref() == Ok("1"),
        // i386 calls to bound native entries run them at the call site (native-dlls.md 6.3)
        direct_native: std::env::var("VMMATE_X86_NDLL_DIRECT").as_deref() != Ok("0"),
        // ... and the block goes on after such a call (`VMMATE_X86_NDLL_DIRECT_CONT=0`: the
        // call ends the block)
        direct_continue: std::env::var("VMMATE_X86_NDLL_DIRECT_CONT").as_deref() != Ok("0"),
        // tier 2: hot loops profiled and compiled as regions (docs/designs/x86-opt-tier.md); on
        // unless =0 (previously off unless exactly 1)
        tier2: if on_unless_0("VMMATE_X86_TIER2") {
            std::env::var("VMMATE_X86_TIER2_ITERS")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|n| (1..=4096).contains(n))
                .unwrap_or(32)
        } else {
            0
        },
        // a loop head is profiled at its 8th back-edge exit (Octane profiled 12-26 k
        // heads and gave 90 % of them up; `VMMATE_X86_TIER2_HEAT`, 1..=4096)
        tier2_heat: std::env::var("VMMATE_X86_TIER2_HEAT")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=4096).contains(n))
            .unwrap_or(8),
        // ... and only for a back edge from at most 4 KiB after its head (Octane's
        // builtins tail-jump to builtins placed before them; `VMMATE_X86_TIER2_SPAN`, 0: any)
        tier2_span: std::env::var("VMMATE_X86_TIER2_SPAN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4096),
        // ... with at most 1 % of the time spent profiling (`VMMATE_X86_TIER2_BUDGET`
        // per mille, 0: no budget)
        tier2_budget: std::env::var("VMMATE_X86_TIER2_BUDGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10),
        // tier 2 for i386 guests too (docs/designs/x86-t2-i386.md); on unless =0 since the XPERF
        // flips, and only where tier 2 is on
        tier2_i386: on_unless_0("VMMATE_X86_TIER2_I386"),
        // boundary counters (VMMATE_BOUNDARY_STATS=1): inline x64 -> ARM64EC calls
        ec_count_off: if vmmate_bstats::enabled() {
            EC_CELL_OFF as u32
        } else {
            0
        },
        // i386 flag liveness followed into direct calls' targets (x86-emulator.md 10.47)
        flags_through_calls: on_unless_0("VMMATE_X86_FLAGS_CALLS"),
        // x64 flags live across calls and returns (=0: the Windows x64 ABI rule)
        x64_flags_calls: std::env::var("VMMATE_X86_X64_FLAGS_CALLS").as_deref() != Ok("0"),
        // HeapAlloc/HeapFree import calls served by vmmate-heap's leaves (=0: off)
        x64_heap: std::env::var("VMMATE_X86_X64_HEAP").as_deref() != Ok("0"),
        // the flags in a guest exception's context are the guest's at the fault (audit F3; =0:
        // flag liveness counts flag readers alone)
        fault_flags: on_unless_0("VMMATE_X86_FAULT_FLAGS"),
        // a split locked operation stops the other emulated threads (audit B5; =0: the striped
        // lock alone)
        split_lock_exact: on_unless_0("VMMATE_X86_SPLIT_LOCK_EXACT"),
        // no DMB on returns from native code under it, the stopper's barrier instead,
        // default off: =1 turns it on; a stop pays a barrier per thread in
        // native code
        split_asym: std::env::var("VMMATE_X86_SPLIT_ASYM").as_deref() == Ok("1"),
        // blocks go on after guest calls (x86-emulator.md 10.47)
        call_cont: on_unless_0("VMMATE_X86_CALL_CONT"),
        // `call $+5` as a push (x86-emulator.md 10.47)
        call_next: on_unless_0("VMMATE_X86_CALL_NEXT"),
        // no lazy-flags store for CF going into INC/DEC (x86-emulator.md 10.47)
        cf_into_incdec: on_unless_0("VMMATE_X86_CF_INCDEC"),
        // YMM upper-half copies kept across self-loop back edges (x86-emulator.md 10.47 (d))
        ycache_loop: on_unless_0("VMMATE_X86_YCACHE_LOOP"),
        // blocks of code pages given up on check their bytes at entry (XS1; on unless =0 since
        // the XPERF flips: stale code on given-up pages)
        given_up_checks: on_unless_0("VMMATE_X86_GIVENUP_CHECK"),
        // =all: every block checks its bytes at entry, the first stale ones logged
        check_every_block: std::env::var("VMMATE_X86_GIVENUP_CHECK").as_deref() == Ok("all"),
        // with =all, ntdll's x64 system-call stubs stay inline (diagnostic)
        check_keeps_inline_stubs: std::env::var("VMMATE_X86_GIVENUP_CHECK_INLINE").as_deref()
            == Ok("1"),
        // Diagnostics: the stale scan's kept bytes, and a pure per-block delay
        stale_scan: stale_scan_ms().is_some(),
        block_spin: std::env::var("VMMATE_X86_BLOCK_SPIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        // blocks go on through chains of Jccs reading one producer's NZCV (x86-emulator.md 10.47)
        nzcv_into_jcc: on_unless_0("VMMATE_X86_NZCV_JCC"),
        // x87 zones kept open across direct links into x87 blocks (x86-emulator.md 10.47)
        x87_zone_links: on_unless_0("VMMATE_X86_X87_ZONE_LINKS"),
        // helper forms translated natively (x86-emulator.md 10.47, XC1 lever (c))
        native_forms: on_unless_0("VMMATE_X86_NATIVE_FORMS"),
        // MASKMOVDQU stored natively (x86-emulator.md 10.54); on unless =0 (10.55)
        maskmov_inline: vmmate_x86::jit::maskmov_switch(),
        // monomorphic inline caches for indirect calls and jumps (x86-emulator.md 10.48):
        // both by default since the all-on build, VMMATE_X86_IC=calls or =jumps one of them,
        // =0 none
        ic_calls: !matches!(std::env::var("VMMATE_X86_IC").as_deref(), Ok("0" | "jumps")),
        ic_jumps: !matches!(std::env::var("VMMATE_X86_IC").as_deref(), Ok("0" | "calls")),
        // statistics: table probes, indirect-stub entries and inline-cache hits counted
        count_ind: std::env::var("VMMATE_X86_COUNT_IND").as_deref() == Ok("1"),
        // blocks dropped by write faults revived when their bytes are unchanged (XPERF-JITAPP,
        // docs/designs/x86-jitapp.md); on unless =0 since the XPERF flips
        jitapp: on_unless_0("VMMATE_X86_JITAPP"),
        // a write fault's drop keeps the liveness memos computed from other pages' bytes
        // (OCTANE-JIT 1.1); on unless =0
        smc_trim: on_unless_0("VMMATE_X86_SMC_TRIM"),
        // a flush forgets only the parked blocks with a page in its range (OCTANE-JIT 1.2);
        // on unless =0
        park_range: on_unless_0("VMMATE_X86_PARK_RANGE"),
        // cheaper block edges: return ring, call/ret stack traffic, edge flag helpers
        // (docs/designs/x86-dispatch2.md); on unless =0 since the XPERF flips
        dispatch2: on_unless_0("VMMATE_X86_DISPATCH2"),
        // tier-1 local regions in PE images (docs/designs/x86-region-tier1.md): on (cap 256)
        // unless =0; =1,<cap> sets the cap
        region_max: vmmate_x86::jit::region_switch(Some(
            std::env::var("VMMATE_X86_REGION").as_deref().unwrap_or("1"),
        )),
        // media-kernel SIMD codegen (XPERF-AVX): every lever unless =0 (or a lever list)
        avxq: vmmate_x86::jit::avxq_switch(),
        // loop heads start a 64-byte window in the code cache (XPERF-D2PLACE,
        // docs/designs/x86-align.md): on unless =0; =all every block
        align: vmmate_x86::jit::align_switch(std::env::var("VMMATE_X86_ALIGN").ok().as_deref()),
        // translated MMX writes leave the x87 doubles to their readers (XPERF-MMXLAZY);
        // on unless =0 (with X87_F64 and X87_RANGE)
        mmx_lazy: on_unless_0("VMMATE_X86_MMXLAZY"),
        // guest busy-waits (poll loops) back off after spinning 50 us (SPIN-THREADS,
        // docs in vmmate_x86::jit::spinwait); off unless =1
        spinwait: spinwait_from_env(),
        // RDTSC scaled to >= 1 GHz (FEX's SmallTSCScale) and PAUSE as ISB (TSC-PAUSE);
        // each off unless =1. The shift is process-wide: the interpreter and CPUID
        // leaf 0x15 follow it.
        tsc_shift: vmmate_x86::cpuid::set_tsc_scale(
            std::env::var("VMMATE_X86_TSC_SCALE").as_deref() == Ok("1"),
        ),
        // SPIN-PARK (MISMATCH-CPU row 10): on with VMMATE_SPIN_PARK's x86 half unless
        // VMMATE_X86_PAUSE_ISB names a value (=1 on, anything else off)
        pause_isb: match std::env::var("VMMATE_X86_PAUSE_ISB") {
            Ok(v) => v == "1",
            Err(_) => vmmate_x86::jit::spinwait::spin_park_from(
                std::env::var("VMMATE_SPIN_PARK").ok().as_deref(),
            ),
        },
        // PREFETCHh / PREFETCHW as PRFUM; off unless =1
        prefetch: std::env::var("VMMATE_X86_PREFETCH").as_deref() == Ok("1"),
        // LFENCE/SFENCE without a barrier under TSO; on unless =0
        fence_lite: on_unless_0("VMMATE_X86_FENCE_LITE"),
        // a block's first RDTSC as a plain counter read; on unless =0, and only
        // with fence_lite
        rdtsc_plain: on_unless_0("VMMATE_X86_RDTSC_PLAIN") && on_unless_0("VMMATE_X86_FENCE_LITE"),
        // LOCK BT*/NEG/NOT and misaligned-within-16-bytes locked operands as LSE atomics;
        // on unless =0
        lock_inline: on_unless_0("VMMATE_X86_LOCK_INLINE"),
        // a 2/4/8-byte locked operand's LSE atomic without the 16-byte granule test: a split
        // one takes the alignment fault into the split-lock helper, and the site is
        // back-patched to test first; on unless =0
        lock_faultsplit: on_unless_0("VMMATE_X86_LOCK_FAULTSPLIT"),
        // FEAT_AFP (M4+): AH/FIZ/NEP in generated code, scalar SSE straight into the
        // destination (unverified on hardware); off unless =1, and only where
        // the host has FEAT_AFP and native_fpcr is off
        afp: std::env::var("VMMATE_X86_AFP").as_deref() == Ok("1")
            && vmmate_x86::jit::has_afp()
            && !native_fpcr(),
        // flag work inline: TZCNT/LZCNT/BSF/BSR's undefined flags defined, SHRD's OF, full
        // materializations, conditions and saved CFs of unknown producers (XPERF-FLAGINL);
        // on unless =0
        flag_inline: on_unless_0("VMMATE_X86_FLAGINL"),
        // PUSH as one pre-index STR, POP r as one post-index LDR (XLAT-2X PUSHIDX);
        // off unless =1
        push_index: std::env::var("VMMATE_X86_PUSHIDX").as_deref() == Ok("1"),
        // XLAT-LINK (docs/designs/x86-xlink.md): tier 2's loop safe points and RET forwarding across joins;
        // on unless =0
        t2_poll: on_unless_0("VMMATE_X86_T2POLL"),
        t2_ret_fwd: on_unless_0("VMMATE_X86_T2RETFWD"),
        // XLAT-LINK: tier 1's CALL return-address literal (i386) and the ring push without its
        // wrap (dispatch2); on unless =0
        call_lit: on_unless_0("VMMATE_X86_CALLLIT"),
        ring_fault: on_unless_0("VMMATE_X86_RINGFAULT"),
        // a run starts on the return ring the last one left when the host ran the RET its top
        // entry predicts (a WoW64 system call; RING-KEEP); on unless =0
        ring_keep: on_unless_0("VMMATE_X86_RING_KEEP"),
        // 128 MiB code caches instead of 64 MiB (XPERF-CC128); on unless =0
        cc128: std::env::var("VMMATE_X86_CC128").as_deref() != Ok("0"),
        // up to n live code caches with FIFO eviction of the oldest (XPERF-UNITS);
        // off unless 2..=6
        cache_units: std::env::var("VMMATE_X86_CACHE_UNITS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        // retired code caches unmapped once no thread can be in them (XPERF-RECLAIM)
        cache_reclaim: std::env::var("VMMATE_X86_CACHE_RECLAIM").as_deref() == Ok("1"),
        // translations reuse one code buffer (XPERF-XLATECUT); on unless =0
        xlate_pool: std::env::var("VMMATE_X86_XLATE_POOL").as_deref() != Ok("0"),
        // every Jcc canonical at its start, no eager retranslation (XPERF-XLATECUT);
        // on unless =0
        xlate_jcc: std::env::var("VMMATE_X86_XLATE_JCC").as_deref() != Ok("0"),
        // blocks found without the lock through a second-level index, link exits deferred while
        // the lock is busy (LOCKFREE-HITS); on unless =0
        lockfree_hits: std::env::var("VMMATE_X86_LOCKFREE_HITS").as_deref() != Ok("0"),
        // i386 displacements into the access's offset, behind a guard at 4 GB (XPERF-ADDR32FOLD);
        // on unless =0, and off when the guard is not held (under Wine the loader's
        // VMM_A32GUARD segment holds it; an older loader's image at 4 GB does not)
        addr32_fold: on_unless_0("VMMATE_X86_ADDR32FOLD"),
        // adjacent i386 MOVs share the address computed for the first (ADDR32CARRY;
        // only with ADDR32FOLD and its guard); on unless =0
        addr32_carry: on_unless_0("VMMATE_X86_ADDR32CARRY"),
        // TIER3 stage 1 (docs/designs/x86-tier3.md): STATEMAP, FLAGS2, YWB and UNIT[=1[,cap]] on
        // unless =0; FUNC=1 turns all four on, FUNC=0 all off, and each one's
        // own =0 kills it; FLAGS2 and YWB only with STATEMAP (vmmate_x86::jit::func_from)
        statemap: func.statemap,
        flags2: func.flags2,
        ywb: func.ywb,
        unit_cap: func.unit_cap,
        // tier-1 inlining of short leaf callees at direct CALLs (CALLINL,
        // docs/designs/xlat-2x-plan.md 8); on unless =0 (i386 too),
        // VMMATE_X86_CALLINL_MAX caps the callee; VMMATE_X86_CALLINL_BIG image leaves stay 0
        // on i386 unless set (x64: x64_config defaults to 136)
        call_inline: on_unless_0("VMMATE_X86_CALLINL"),
        call_inline_max: call_inline_max(std::env::var("VMMATE_X86_CALLINL_MAX").ok().as_deref()),
        call_inline_big: call_inline_big(
            std::env::var("VMMATE_X86_CALLINL_BIG").ok().as_deref(),
            0,
        ),
        call_inline_tail: false,
        // CALLINL-U: function units inline short leaf callees
        // (docs/designs/x86-callinl-unit.md); on unless =0, whatever VMMATE_X86_CALLINL says
        call_inline_unit: on_unless_0("VMMATE_X86_CALLINL_UNIT"),
        // CALLINL-X87: inlined leaves may hold x87 code, with an inlining switch on;
        // on unless =0
        call_inline_x87: on_unless_0("VMMATE_X86_CALLINL_X87"),
        // HOT-TIER stage B: tier 2 seeds at hot function entries too
        // (docs/designs/x86-t2-func.md); on unless =0, in force where tier 2 is (VMMATE_X86_TIER2,
        // for i386 code VMMATE_X86_TIER2_I386); _HOT calls before a head asks (1..=2^30), _K
        // invocations profiled (1..=256), _CALLOUT continuations (on unless =0, only with it)
        tier2_func: on_unless_0("VMMATE_X86_T2FUNC"),
        t2func_hot: env_in("VMMATE_X86_T2FUNC_HOT", 1..=1 << 30)
            .unwrap_or(vmmate_x86::jit::T2FUNC_HOT_DEFAULT),
        t2func_k: env_in("VMMATE_X86_T2FUNC_K", 1..=256)
            .unwrap_or(vmmate_x86::jit::T2FUNC_K_DEFAULT),
        t2func_callout: on_unless_0("VMMATE_X86_T2FUNC_CALLOUT"),
        // HOT-TIER stage B+ (docs/designs/x86-t2-func.md §10): indirect call-outs
        // (only with _CALLOUT) and the frame exit's inline RET; default off, =1 turns it on
        t2func_icall: std::env::var("VMMATE_X86_T2FUNC_ICALL").as_deref() == Ok("1"),
        t2func_ret: std::env::var("VMMATE_X86_T2FUNC_RET").as_deref() == Ok("1"),
        // RCP/RSQRT without FPSR access, native shuffles, conversions and CMPPS/PD ORD/UNORD
        // (SIMDLOWER, docs/designs/xlat-2x-plan.md 9); on unless =0 (ship-ON rule)
        simd_lower: on_unless_0("VMMATE_X86_SIMDLOWER"),
        // XMM copies tracked so SHUFPS of a copy is a single-source permute, permutes in fewer
        // words, aligned displacements kept in the access (XLAT-2X SHUF1); on unless =0
        shuf_single: on_unless_0("VMMATE_X86_SHUF1"),
        maddubs_keep: on_unless_0("VMMATE_X86_MADDKEEP"),
        maddubs_keep_wide: false,
        avx2_fast: false,
        // OPT-X64 Item 5: x64_config sets save_cf_stub; i386 stays off until its
        // execution cases run (they skip on macOS without window32).
        save_cf_stub: false,
        rep_chunk: on_unless_0("VMMATE_X86_REPCHUNK"),
        // MMX registers' copies in v24..v31 within MMX runs (OPT-X64 MMXV); on
        // unless =0 (ship-all-ON)
        mmxv: on_unless_0("VMMATE_X86_MMXV"),
        // two-source SHUFPS as two independent lane-pair moves and one combine (OPT-X64 SHUF2);
        // on unless =0
        shuf_two: on_unless_0("VMMATE_X86_SHUF2"),
        // immediate blends as MOVI + BIT (OPT-X64 BLENDM); on unless =0
        blend_mask: on_unless_0("VMMATE_X86_BLENDM"),
        // TZCNT/LZCNT/POPCNT in place, 32-bit DIV with EDX zero as one UDIV (OPT-X64 INTFAST);
        // on unless =0
        int_fast: on_unless_0("VMMATE_X86_INTFAST"),
        // XOR/SUB r,r and PXOR x,x zeroed with no read of the old value (ZEROIDIOM);
        // on unless =0
        zero_idiom: on_unless_0("VMMATE_X86_ZEROIDIOM"),
        // page-split bulk REP MOVS / STOS (OPT-REPSTR); on unless =0
        // (correct means default on)
        rep_bulk: on_unless_0("VMMATE_X86_REPBULK"),
        // deferred NaN runs fold into two accumulators in turn (OPT-NANACC2); on
        // unless =0
        nan_acc2: on_unless_0("VMMATE_X86_NANACC2"),
        // MMX writes kept unstored between instructions that cannot raise (OPT-X64 MMXWB,
        // with MMXV); on unless =0
        mmxwb: on_unless_0("VMMATE_X86_MMXWB"),
        // MMX self-loops branch past their run prologue (OPT-X64 MMXWARM);
        // on unless =0
        mmx_warm: on_unless_0("VMMATE_X86_MMXWARM"),
        // MMX values kept in their pool registers across forms that may fault, through state
        // records (OPT-X64 MMXR; with MMXV, MMXWB, STATEMAP, MMXLAZY); on
        // unless =0
        mmxr: on_unless_0("VMMATE_X86_MMXR"),
        // MMX self-loops keep their MMX copies in the pool registers across the back edge
        // (OPT-X64 MMXLOOP; with MMXWARM and MMXR); on unless =0
        mmx_loop: on_unless_0("VMMATE_X86_MMXLOOP"),
        // 14-register vector pool v18..v31 (OPT-X64 S1); on unless =0 (duets x264-t1
        // 1.0018, 7z-t1 0.9996)
        vra: on_unless_0("VMMATE_X86_VRA"),
        // a self-loop's body twice, the second copy looping with its record pending (OPT-X64
        // LOOPSTEADY; acts under FLAGS2); on unless =0
        loop_steady: on_unless_0("VMMATE_X86_LOOPSTEADY"),
        // straight-line SIMD runs as blocks of up to 256 guest instructions instead of 64
        // (OPT-X64 BLOCKSIMD); on unless =0, a number sets the cap (at most 512)
        max_block_insts_simd: vmmate_x86::jit::block_simd_switch(
            std::env::var("VMMATE_X86_BLOCKSIMD").ok().as_deref(),
        ),
        // a miss outside any image translated outside the translation lock, checked against
        // its bytes after write-protect (OCTANE-JIT STAGE-JIT); on unless =0
        stage_jit: on_unless_0("VMMATE_X86_STAGE_JIT"),
        // pre-translate and pre-link atomic-adjacent image blocks ahead of a miss under
        // separate lock holds so threads do not stall between a read and an atomic exchange
        // (docs/designs/x86-emulator.md 10.65); on unless =0
        prelock: on_unless_0("VMMATE_X86_PRELOCK"),
        // a fall-through superblock at every address: a Jcc whose taken side leaves goes on, the
        // taken edge its own link slot (OPT-OCTANE-JIT FALLSB,
        // docs/designs/x86-fallsb.md; acts under NZCV_JCC); off unless =1 (on JVMs its
        // larger translations fill the code cache 3-4x faster, about doubling memory and CPU)
        fallsb: std::env::var("VMMATE_X86_FALLSB").as_deref() == Ok("1"),
        // ... and a Jcc back to its entry a back edge inside it (FALLSB_BACK, row 3.2); on
        // unless =0, inert while FALLSB is off
        fallsb_back: on_unless_0("VMMATE_X86_FALLSB_BACK"),
        // ... and a Jcc it went on past keeps the FLAGS2 record pending, written on the taken
        // exit alone (FALLSB_F2); on unless =0, inert while FALLSB is off
        fallsb_f2: on_unless_0("VMMATE_X86_FALLSB_F2"),
        // ... but no superblock where code is rewritten often: a host page whose translations
        // came back from other bytes after writes, or JIT code while translations made again
        // after writes hold a quarter of the cache (FALLSB_CHURN); on unless =0, inert
        // while FALLSB is off
        fallsb_churn: on_unless_0("VMMATE_X86_FALLSB_CHURN"),
        // block-ending Jcc sinks a pending FLAGS2 record to the edge that reads flags when at
        // most one edge does (OPT-OCTANE-FLAGS JCC_SINK); x64_config
        // turns it on unless =0; i386 stays opt-in (=1)
        jcc_sink: std::env::var("VMMATE_X86_JCC_SINK").as_deref() == Ok("1"),
        // V8 hot-idiom codegen: IMUL+JO, narrow TEST/AND imm, TBZ/TBNZ/CBZ/CBNZ
        // (OPT-OCTANE-FLAGS V8_CODEGEN); x64_config turns it on
        // unless =0; i386 stays opt-in (=1)
        v8_codegen: std::env::var("VMMATE_X86_V8_CODEGEN").as_deref() == Ok("1"),
        // lazy fault-time flag producers for IMUL, immediate shifts, and TEST/CMP imm
        // (OPT-OCTANE-FLAGS LAZY_FAULT_FLAGS); off unless =1
        lazy_fault_flags: std::env::var("VMMATE_X86_LAZY_FAULT_FLAGS").as_deref() == Ok("1"),
        // the shared indirect stub probes the hit index for a target the table misses
        // (OCTANE-JIT 2.1 part 2, docs/designs/x86-smc-hold.md); on unless =0
        ind_probe: on_unless_0("VMMATE_X86_IND_PROBE"),
        // FLAGS2's pending records for 8/16-bit CMP/TEST and memory operands (FLAGX);
        // on unless =0
        flagx: on_unless_0("VMMATE_X86_FLAGX"),
        // x86 flags in host NZCV at every tier-1 block edge (NZCV-CARRIER);
        // off for x64 unless VMMATE_X86_NZCV_CARRIER is set
        // (=0 off, =1 on; i386_config turns it on by default), and only with FEAT_FlagM
        nzcv_carrier: nzcv_carrier_env(false).0,
        // RMW memory destinations and INC/DEC with pending flag records, CF saved by one byte
        // store (OPT-XLATE-RMW); on unless =0 (correct means default on)
        rmw_pend: on_unless_0("VMMATE_X86_RMW_PEND"),
        // pending flag records across the CALLs and RETs a translation sees (I386-FSCOPE);
        // every lever unless VMMATE_X86_FSCOPE=0 (or a list: inl, call)
        fscope: vmmate_x86::jit::fscope_switch(),
        // 8/16-bit register forms and SETcc without dead merge words (OPT-XLATE-RMW NARROW);
        // on unless =0 (correct means default on)
        narrow_fast: on_unless_0("VMMATE_X86_NARROW"),
        // LAHF/SAHF/PUSHF/POPF through the NZCV carrier, no helper (OPT-XLATE-RMW FLAGSNZCV);
        // on unless =0 (correct means default on)
        flags_nzcv: on_unless_0("VMMATE_X86_FLAGS_NZCV"),
        // SHLD/SHRD with dead flags without the count-zero branch (OPT-XLATE-RMW SHLDFAST);
        // on unless =0 (correct means default on)
        shld_fast: on_unless_0("VMMATE_X86_SHLD_FAST"),
        // the carrier form written at once for a RET (CARRIER_REC); on unless =0
        // (correct means default on)
        carrier_rec: on_unless_0("VMMATE_X86_CARRIER_REC"),
        // 32/64-bit SAR/ADD/SHL/DEC/INC/SHR via Stubs::carrier_dyn (OPT-X64 CARRIER_DYN_EXT);
        // on unless =0
        carrier_dyn_ext: on_unless_0("VMMATE_X86_CARRIER_DYN_EXT"),
        // redundant mrs/msr nzcv trim on Inl::Ret, ycache_loop/warm_back, and intact-NZCV
        // carrier_out (OPT-X64 CARRIER_EDGE_TRIM); on unless =0
        carrier_edge_trim: on_unless_0("VMMATE_X86_CARRIER_EDGE_TRIM"),
        // exact B.cond retargeting in Jit::patch_slot; on unless =0
        bcond_exact: on_unless_0("VMMATE_X86_BCOND_EXACT"),
        // hoist ring_pop before state_canon and inline carrier_out in Op::Ret;
        // on unless =0
        ret_hoist: on_unless_0("VMMATE_X86_RET_HOIST"),
        // pure-ARM64 stub_materialize fast path; on unless =0
        stub_mat: on_unless_0("VMMATE_X86_STUB_MAT"),
        // backward BL to strict pure_ret_leaf skips entry poll; on unless =0
        leaf_poll: on_unless_0("VMMATE_X86_LEAF_POLL"),
        // trim filled-IC miss path (b chk -> NOP) and omit dead bits32 EC_MAP check;
        // on unless =0
        ic_miss_trim: on_unless_0("VMMATE_X86_IC_MISS_TRIM"),
        // guarded monomorphic-IC leaf inlining at hot CallInd sites; on unless =0
        ic_callinl: on_unless_0("VMMATE_X86_IC_CALLINL"),
        // per-site guard-miss deopt threshold for J4 (0 = off; default 64)
        ic_callinl_deopt: ic_callinl_deopt(
            std::env::var("VMMATE_X86_IC_CALLINL_DEOPT").ok().as_deref(),
        ),
        ..Config::default()
    }
}

fn callinl_stats_line(count_ind: bool) -> String {
    let count = |c: &std::sync::atomic::AtomicU64| {
        if count_ind {
            c.load(Ordering::Relaxed).to_string()
        } else {
            "n/a".to_string()
        }
    };
    let unit_sites = vmmate_x86::jit::CALLINL_UNIT_SITES.load(Ordering::Relaxed);
    let sites = vmmate_x86::jit::CALLINL_SITES.load(Ordering::Relaxed);
    format!(
        "vmmate-x86: process: callinl: inlined sites {sites} (block {} unit {unit_sites} x87 leaf {} big leaf {}) guard misses {} (unit {}) ic inline sites {} guard misses {} deopts {} deopt slots {}/{} no slot {}",
        sites.saturating_sub(unit_sites),
        vmmate_x86::jit::CALLINL_X87_SITES.load(Ordering::Relaxed),
        vmmate_x86::jit::CALLINL_BIG_SITES.load(Ordering::Relaxed),
        count(&vmmate_x86::jit::CALLINL_MISSES),
        count(&vmmate_x86::jit::CALLINL_UNIT_MISSES),
        vmmate_x86::jit::IC_CALLINL_SITES.load(Ordering::Relaxed),
        count(&vmmate_x86::jit::IC_CALLINL_MISSES),
        vmmate_x86::jit::IC_CALLINL_DEOPTS.load(Ordering::Relaxed),
        vmmate_x86::jit::IC_CALLINL_DEOPT_SLOTS_USED.load(Ordering::Relaxed),
        vmmate_x86::jit::IC_DEOPT_SLOTS,
        vmmate_x86::jit::IC_CALLINL_NOSLOT.load(Ordering::Relaxed),
    )
}

/// `VMMATE_X86_IC_CALLINL_DEOPT`: per-site guard-miss threshold before
/// deoptimizing a guarded inlined `CallInd` back to plain IC (`0` = off, keeping block code
/// byte-identical while the `enter` stub still reserves `FRAME_IC_MISS`; unset or non-numeric =
/// `IC_CALLINL_DEOPT_DEFAULT`).
fn ic_callinl_deopt(v: Option<&str>) -> u32 {
    v.and_then(|s| s.trim().parse::<u32>().ok())
        .map_or(vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT, |n| {
            n.min(1 << 30)
        })
}

/// `VMMATE_X86_CALLINL_BIG`: the image-leaf cap in guest instructions, at most
/// CALL_INLINE_BIG (0: off); `default` when unset or not a number (CALL_INLINE_BIG on x64, 0 on
/// i386).
fn call_inline_big(v: Option<&str>, default: u32) -> u32 {
    v.and_then(|s| s.trim().parse::<u32>().ok())
        .map_or(default, |n| n.min(vmmate_x86::jit::CALL_INLINE_BIG))
}

/// `VMMATE_X86_CALLINL_MAX`: the callee cap in guest instructions, clamped to
/// 1..=CALL_INLINE_MAX; the default when unset or not a number.
fn call_inline_max(v: Option<&str>) -> u32 {
    v.and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(vmmate_x86::jit::CALL_INLINE_DEFAULT, |n| {
            n.clamp(1, vmmate_x86::jit::CALL_INLINE_MAX)
        })
}

/// `VMMATE_X86_HELPER_PROFILE`: any value counts interpreter-helper executions (printed with
/// `VMMATE_X86_STATS` at thread exit); `<ms>[,<every ms>]` also prints them to stderr after
/// `ms`; a directory (contains '/') writes `<dir>/<pid>-<emu>.json` at process and thread exit
/// and every `VMMATE_X86_HELPER_PROFILE_EVERY` ms (default 10000), with executed-instruction
/// counts (vmmate_x86::jit::coverage).
pub(crate) fn profile_from_env(emu: &'static str) {
    let Ok(v) = std::env::var("VMMATE_X86_HELPER_PROFILE") else {
        return;
    };
    vmmate_x86::jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    if v.contains('/') {
        let every = std::env::var("VMMATE_X86_HELPER_PROFILE_EVERY")
            .ok()
            .and_then(|x| x.parse().ok())
            .unwrap_or(10_000);
        vmmate_x86::jit::coverage::enable(&v, emu, every);
        return;
    }
    let mut it = v.split(',').map(|x| x.parse::<u64>().ok());
    if let Some(after) = it.next().flatten() {
        vmmate_x86::jit::start_helper_report(after, it.next().flatten().unwrap_or(0));
    }
}

/// Parameters of `unix_process_init` (PE: `struct xt_process_params`).
#[repr(C)]
pub struct ProcessParams {
    pub ec_bitmap: u64,
    pub kusd: u64,
    /// out: 1 = run in direct-call mode (default), 0 = through unix calls
    pub direct: u64,
    pub run: u64,
    pub get_context: u64,
    pub set_context: u64,
    pub flush: u64,
    /// in: PE function resolving an x64 address through ntdll's __os_arm64x_check_call
    pub resolve_x64: u64,
    /// in: an x64 `ret` instruction outside EC code (return address of entry thunks entered
    /// with a misaligned x64 stack; the PE side's native_call uses it too)
    pub x64_ret: u64,
    /// out: void (struct xt_thread *, const u64 range[2]): a kernel write is coming
    pub unprotect: u64,
    /// in: the PE side's `enter_run_loop(struct xt_thread *)`
    pub enter: u64,
    /// out: u64 (struct xt_thread *, NULL): deliver a suspension deferred in the emulator's own
    /// code; 1 when a context was set meanwhile
    pub serve: u64,
    /// in: the PE side's own image range (its ARM64 code is never x64 code)
    pub pe_lo: u64,
    pub pe_hi: u64,
    /// out: the PF_* bits BTCpu64IsProcessorFeaturePresent reports (bit n = PF n), from the
    /// emulator's CPUID profile (vmmate_x86::cpuid): CPUID and PF_* cannot disagree
    pub pf_mask: u64,
    /// out: the XSTATE features (XCR0 bits) the OS view reports for x64 code: 3 (x87|SSE), or
    /// 7 with `VMMATE_X86_XSTATE=1` and an AVX profile (the PE side then publishes each
    /// thread's YMM upper halves in its CPU area's EmulatorData[2], engine patch
    /// arm64ec-xstate-ymm)
    pub xstate: u64,
    /// out: void (u64 feature, u64 present) when `VMMATE_X86_CPUID_TRACE` is set, else 0
    pub trace_pf: u64,
    /// out: [`xt_x87_ctx_fill`], [`xt_x87_ctx_load`] and [`xt_x87_ctx_capture`], or 0 with
    /// `VMMATE_X86_X87_CTX=0`
    pub x87_fill: u64,
    pub x87_load: u64,
    pub x87_capture: u64,
    /// in: ntdll's `vmmate_heap_x64_abi` (0: none), RtlAllocateHeap and RtlFreeHeap as x64
    /// import slots hold them (the x64 heap binding, `vmmate_x86::jit::native::X64Heap`)
    pub heap_abi: u64,
    pub heap_alloc: u64,
    pub heap_free: u64,
}

/// `VMMATE_X86_XSTATE`: `1` (x64 only) or `all` (x64 and i386), default off until the
/// block's A/B: contexts and exception frames carry the AVX state (x86-avx.md M2, M3 for i386).
fn xstate_switch() -> (bool, bool) {
    static ON: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *ON.get_or_init(|| xstate_parse(std::env::var("VMMATE_X86_XSTATE").ok().as_deref()))
}

/// (x64, i386) of a `VMMATE_X86_XSTATE` value.
fn xstate_parse(v: Option<&str>) -> (bool, bool) {
    match v.map(str::trim) {
        Some("1") => (true, false),
        Some(v) if v.eq_ignore_ascii_case("all") => (true, true),
        _ => (false, false),
    }
}

/// x64 contexts carry YMM (M2).
pub fn xstate_on() -> bool {
    xstate_switch().0
}

/// The XSTATE features the OS view reports for x64 code: AVX only when switched on and the
/// profile has it.
pub fn xstate_features() -> u64 {
    xstate_for(xstate_on())
}

/// The XSTATE features i386 contexts carry (M3, `VMMATE_X86_XSTATE=all`): YMM0-7.
pub fn xstate32_features() -> u64 {
    xstate_for(xstate_switch().1)
}

fn xstate_for(on: bool) -> u64 {
    if on {
        vmmate_x86::cpuid::xstate_features(vmmate_x86::cpuid::table())
    } else {
        3
    }
}

/// `trace_pf` of the process params: one IsProcessorFeaturePresent query (C ABI, direct call).
pub extern "C" fn xt_trace_pf(feature: u64, present: u64) -> u64 {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    vmmate_x86::cpuid::trace_pf(feature as u32, present != 0);
    0
}

/// A guest thread that could not switch to hardware TSO, which the process's translations need
/// (they order no memory access): end the process as a crash. SIGABRT goes back to its default
/// action first, so Wine never turns it into a guest exception (see [`exit_on_panic`]); the
/// kernel's EXC_CRASH then reaches the controller's crash port, which writes
/// `<time>-<pid>-host.txt` into the environment's crash directory (an
/// `_exit` was a plain exit status with no report).
fn tso_refused(kind: &str, teb: u64) -> ! {
    eprintln!(
        "vmmate-x86: hardware TSO refused for {kind}thread teb {teb:#x}, which the process's code needs: aborting"
    );
    // SAFETY: signal(2) with SIG_DFL and abort(3) are always safe to call.
    unsafe {
        libc::signal(libc::SIGABRT, libc::SIG_DFL);
        libc::abort()
    }
}

/// A panic in the emulator ends the process with its message (exit status 134) instead of
/// aborting: Wine delivers SIGABRT to the guest as an exception, whose dispatch re-entered the
/// emulator on the panicking thread, which still held the translation lock, and the process
/// hung with 20 threads on that lock (Black Myth: Wukong). Installed
/// once by the first process init (x64 or WoW64).
fn exit_on_panic() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            report(info);
            const MSG: &[u8] = b"vmmate-x86: panic: ending the process (status 134)\n";
            // SAFETY: write(2) and _exit(2) are always safe to call.
            unsafe {
                libc::write(2, MSG.as_ptr() as *const c_void, MSG.len());
                libc::_exit(134)
            }
        }));
    });
}

/// # Safety
/// `args` points at a [`ProcessParams`].
pub unsafe extern "C" fn unix_process_init(args: *mut c_void) -> u32 {
    // (not in xtajit's unit tests: their process-init test would turn every later failing
    // assertion into an exit with 134)
    #[cfg(not(test))]
    exit_on_panic();
    #[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
    pgodump::start();
    // this thread's thread-locals with the suspend signals blocked, then the SIGUSR1 handler:
    // it is what defers a suspension during the set-up below
    suspend::make_ready();
    suspend::install();
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    let p = unsafe { &mut *(args as *mut ProcessParams) };
    PROC.ec_bitmap.store(p.ec_bitmap, Ordering::Relaxed);
    PROC.resolver.store(p.resolve_x64, Ordering::Relaxed);
    PROC.x64_ret.store(p.x64_ret, Ordering::Relaxed);
    mem::set_kusd_redirect(p.kusd);
    // before the JIT's configuration: it emits the ec_call counter only when counting is on
    vmmate_bstats::unix::open_from_env(vmmate_bstats::module::XTAJIT);
    *PROC.cfg.lock().unwrap() = Some(config_from_env());
    mem::set_split_stop_rate(split_stop_rate());
    PROC.stats.store(
        std::env::var_os("VMMATE_X86_STATS").is_some(),
        Ordering::Relaxed,
    );
    if let Ok(us) = std::env::var("VMMATE_X86_PROFILE") {
        vmmate_x86::jit::profile::start(us.parse().unwrap_or(500));
    }
    if let Ok(v) = std::env::var("VMMATE_X86_THREADDUMP") {
        let mut it = v.split(',').map(|x| x.parse::<u64>().ok());
        let after = it.next().flatten().unwrap_or(15_000);
        let every = it.next().flatten().unwrap_or(0);
        vmmate_x86::jit::profile::start_thread_dump(after, every);
    }
    guestdump::start(with_threads);
    if let Ok(v) = std::env::var("VMMATE_X86_WALLPROF") {
        let mut it = v.split(',').map(|x| x.parse::<u64>().ok());
        let us = it.next().flatten().unwrap_or(1000);
        let ms = it.next().flatten().unwrap_or(10_000);
        // (a third value: sampling starts that many ms after process start, e.g. past a
        // benchmark's warm-up)
        let delay = it.next().flatten().unwrap_or(0);
        vmmate_x86::jit::profile::start_wall(us, ms, delay);
    }
    profile_from_env("x64");
    // VMMATE_X86_LOCKPROF=1 with VMMATE_X86_LOCKPROF_EVERY=<ms>: the lock profile and the flush
    // counts every <ms> (processes that are killed never print the one at exit)
    if vmmate_x86::jit::lockprof::on()
        && let Some(ms) = std::env::var("VMMATE_X86_LOCKPROF_EVERY")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&ms| ms > 0)
    {
        let _ = std::thread::Builder::new()
            .name("vmmate-lockprof".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    eprintln!(
                        "{} | flushes {} dropping {} lock-free {} | stale scan: stale blocks {} (current cache {}) caches replaced {} retired code: from the table {} after a current entry {} held {} | faults with no guest rip {} (older retired cache {}) | {}",
                        vmmate_x86::jit::lockprof::line(),
                        FLUSHES.load(Ordering::Relaxed),
                        FLUSH_DROPS.load(Ordering::Relaxed),
                        FLUSH_FAST_OUTS.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::FOUND.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::FOUND_CURRENT.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::REPLACED.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::RETIRED_TABLE.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::RETIRED_RING.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::RETIRED_HELD.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::NO_RIP.load(Ordering::Relaxed),
                        vmmate_x86::jit::stalescan::NO_RIP_RETIRED.load(Ordering::Relaxed),
                        vmmate_x86::jit::smc::why_summary()
                    );
                    vmmate_x86::jit::stalescan::log_no_rip();
                }
            });
    }
    // x64 processes too (only the WoW64 init started it): games and apps that are stopped
    // rather than exiting never reach the report at exit
    start_periodic_reports();
    let direct = std::env::var("VMMATE_X86_UNIXCALL").as_deref() != Ok("1");
    // Guest faults: through Wine's emulator fault hook when the engine has it (it resolves W^X
    // flips, write watches and guard pages first and asks us only for what it cannot resolve),
    // else our own SIGSEGV/SIGBUS handlers in front of Wine's. Direct mode: faults happen in
    // "PE context" for Wine, whose handler gets the first try; in unix-call mode Wine sees a
    // fault inside a system call and must not be consulted.
    let hook = fault::install_wine_hook();
    // K5.9: the PEB word that lets other processes' writes skip their code check, before the
    // protection hook can queue anything and before any translation (jit::codeword)
    vmmate_x86::jit::codeword::attach();
    install_protect_hook();
    vmmate_x86::jit::profile::install_dump_signal();
    if !hook {
        fault::install_guest_faults();
        fault::set_chain_first(direct);
    }
    p.direct = direct as u64;
    p.run = xt_run as *const () as u64;
    p.get_context = xt_get_context as *const () as u64;
    p.set_context = xt_set_context as *const () as u64;
    p.flush = xt_flush as *const () as u64;
    p.unprotect = xt_unprotect as *const () as u64;
    p.serve = xt_serve as *const () as u64;
    p.pf_mask = vmmate_x86::cpuid::pf_mask(vmmate_x86::cpuid::table(), false);
    p.xstate = xstate_features();
    p.trace_pf = if vmmate_x86::cpuid::trace_on() {
        xt_trace_pf as *const () as u64
    } else {
        0
    };
    if std::env::var("VMMATE_X86_X87_CTX").as_deref() != Ok("0") {
        p.x87_fill = xt_x87_ctx_fill as *const () as u64;
        p.x87_load = xt_x87_ctx_load as *const () as u64;
        p.x87_capture = xt_x87_ctx_capture as *const () as u64;
    }
    if p.heap_abi != 0 && p.heap_alloc != 0 && p.heap_free != 0 {
        let _ = vmmate_x86::jit::native::X64_HEAP.set(vmmate_x86::jit::native::X64Heap::new(
            p.heap_alloc,
            p.heap_free,
            p.heap_abi,
        ));
    }
    suspend::ENTER_RUN_LOOP.store(p.enter, Ordering::Relaxed);
    suspend::PE_LO.store(p.pe_lo, Ordering::Relaxed);
    suspend::PE_HI.store(p.pe_hi, Ordering::Relaxed);
    if trace() {
        eprintln!(
            "vmmate-x86: process init: ec bitmap {:#x} kusd {:#x} direct {} wine fault hook {} run {:#x} funcs {:p}",
            p.ec_bitmap, p.kusd, direct, hook, p.run, &__wine_unix_call_funcs
        );
        eprintln!(
            "vmmate-x86: process init: x64 heap binding: descriptor {:#x} RtlAllocateHeap {:#x} RtlFreeHeap {:#x}",
            p.heap_abi, p.heap_alloc, p.heap_free
        );
    }
    0
}

fn trace() -> bool {
    std::env::var_os("VMMATE_X86_TRACE").is_some()
}

/// Parameters of `unix_thread_init`.
#[repr(C)]
pub struct ThreadParams {
    pub teb: u64,
    pub emu_stack: u64,
    /// out
    pub thread: u64,
}

/// # Safety
/// `args` points at a [`ThreadParams`].
pub unsafe extern "C" fn unix_thread_init(args: *mut c_void) -> u32 {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    vmmate_x86::mem::prepare_thread();
    #[cfg(feature = "memstats")]
    memstats::start();
    // SAFETY: caller's contract.
    let p = unsafe { &mut *(args as *mut ThreadParams) };
    let shared = process_jit();
    let tso = shared.lock().config().tso;
    // Hardware TSO is a per-thread switch: this runs on the guest thread being initialized
    // (the process-wide code assumes it; process_jit decided on the first thread).
    if tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        // (the process's translations order no memory access: this thread would run them
        // weakly ordered)
        tso_refused("", p.teb);
    }
    if trace() {
        eprintln!("vmmate-x86: thread init teb {:#x}: tso {:?}", p.teb, tso);
    }
    // diagnostic: hardware TSO's switch and native costs, once per process (tsoprobe.rs)
    {
        static PROBED: std::sync::Once = std::sync::Once::new();
        if std::env::var_os("VMMATE_X86_TSO_PROBE").is_some_and(|v| v == "1") {
            PROBED
                .call_once(|| eprint!("{}", vmmate_x86::jit::tsoprobe::run(tso == Tso::Hardware)));
        }
    }
    let emu = Box::new(Emulator::with_shared(shared));
    let dbg = emu.debug_cell();
    let mut cpu = CpuState::new();
    cpu.gs_base = p.teb;
    // Windows starts x64 threads with x87 precision control 53-bit as well (FNINIT's 0x37f
    // is 64-bit; kernel32:thread test_thread_fpu_cw)
    cpu.x87_cw_sw = 0x027f;
    cpu.fpx = fp_exceptions() as u8;
    let t = Box::new(XtThread {
        cpu,
        exit: 0,
        exit_arg: 0,
        emu_stack: p.emu_stack,
        teb: p.teb,
        counters: Counters::default(),
        emu: Box::into_raw(emu),
        fp_sync: Default::default(),
        ndll_hfb: 0,
        cross_seen: crate::suspend::cross_now(),
        fresh: true,
        fp_ctx: false,
        ctx_changed: false,
        mf_raised: false,
        x87_ctx: X87Ctx::default(),
        // SAFETY: plain query of the calling thread (this runs on the guest thread).
        mach: unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) },
        dbg,
        ec_cell: ec_cell(),
        lsus_slot: 0,
        ndll: Default::default(),
        yield_due: false,
        fp_img: [0; 512],
    });
    let t = Box::into_raw(t);
    PROC.threads.lock().unwrap().push(t as usize);
    suspend::set_current(t);
    p.thread = t as u64;
    0
}

/// # Safety
/// `args` is an [`XtThread`] from `unix_thread_init` that no thread is running.
pub unsafe extern "C" fn unix_thread_term(args: *mut c_void) -> u32 {
    // SAFETY: caller's contract.
    unsafe { thread_term(args as *mut XtThread, false) }
}

/// Threads whose emulator state was leaked at exit ([`unix_thread_term_leak`]).
pub static THREAD_LEAKS: AtomicU64 = AtomicU64::new(0);

/// As [`unix_thread_term`], but the state stays allocated: PE `ThreadTerm` (pe/xtajit64.c) calls
/// this when a holder of the thread's YMM halves (engine patch arm64ec xstate-ymm,
/// `EmulatorData[3]`) never released them, e.g. it was TerminateThread'ed inside the copy. The
/// holder may still read the memory, so it is never freed (one `XtThread` per such exit).
///
/// # Safety
/// As [`unix_thread_term`].
pub unsafe extern "C" fn unix_thread_term_leak(args: *mut c_void) -> u32 {
    // SAFETY: caller's contract.
    unsafe { thread_term(args as *mut XtThread, true) }
}

/// # Safety
/// As [`unix_thread_term`].
unsafe fn thread_term(t: *mut XtThread, leak: bool) -> u32 {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    if t.is_null() {
        return 0;
    }
    PROC.threads.lock().unwrap().retain(|&x| x != t as usize);
    // before the free: a SIGUSR1 deferred meanwhile is re-raised when `_defer` drops, and the
    // handler must find no state then (i386 threads end here too)
    suspend::forget_current(t);
    // SAFETY: `t` is alive until the free below.
    vmmate_x86::jit::fault::forget_cpu(unsafe { &raw mut (*t).cpu });
    vmmate_x86::jit::coverage::write(false);
    if leak {
        let n = THREAD_LEAKS.fetch_add(1, Ordering::Relaxed) + 1;
        // SAFETY: `t` is never freed on this path.
        let teb = unsafe { (*t).teb };
        // (not eprintln!: a closed or broken stderr must not panic in thread exit, panic=abort)
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "vmmate-x86: thread teb {teb:#x}: YMM holder never released (terminated inside a context copy?); emulator state leaked ({n} so far)"
        );
        return 0;
    }
    // SAFETY: caller's contract: no thread runs `t`, and it was unregistered above, so this is the
    // last reference to the Box from `unix_thread_init` / `wow::unix_wow_thread_init`; `b.emu` is
    // the emulator Box that init leaked into it, freed only here, once.
    unsafe {
        let b = Box::from_raw(t);
        if PROC.stats.load(Ordering::Relaxed) {
            report(&b);
        }
        drop(Box::from_raw(b.emu));
    }
    0
}

fn report(t: &XtThread) {
    // SAFETY: the thread's emulator is alive while `t` is.
    let js = unsafe { (*t.emu).jit_stats() }.unwrap_or_default();
    eprintln!(
        "vmmate-x86: thread teb {:#x}: runs {} native-exits {} faults {} kusd {} flushes {} emulated {} ms native {} ms | blocks {} guest-insts {} helper-insts {} host-bytes {} dispatches {} links {} exit-link {} exit-dispatch {} compile {} ms flags-call-blocks {} align-pad {} cache-used {} KiB of {} KiB peak {} KiB replaced {}",
        t.teb,
        t.counters.runs,
        t.counters.native_exits,
        t.counters.faults,
        t.counters.kusd_redirects,
        t.counters.flushes,
        t.counters.ns_emulated / 1_000_000,
        t.counters.ns_native / 1_000_000,
        js.blocks,
        js.guest_insts,
        js.helper_insts,
        js.host_bytes,
        js.dispatches,
        js.links,
        js.exit_link,
        js.exit_dispatch,
        js.compile_ns / 1_000_000,
        js.flags_call_blocks,
        js.align_pad,
        js.cache_used >> 10,
        js.cache_size >> 10,
        js.cache_peak >> 10,
        js.cache_replaced
    );
    // the inline caches (VMMATE_X86_IC) and, with VMMATE_X86_COUNT_IND=1, the indirect lookups
    // generated code made (x86-emulator.md 10.48)
    eprintln!(
        "vmmate-x86: thread teb {:#x}: inline caches filled {} given up {} | process: table probes {} indirect-stub entries {} inline-cache hits {} stub index hits {}",
        t.teb,
        js.ic_fills,
        js.ic_off,
        vmmate_x86::jit::ic::PROBES.load(Ordering::Relaxed),
        vmmate_x86::jit::ic::STUB_PROBES.load(Ordering::Relaxed),
        vmmate_x86::jit::ic::HITS.load(Ordering::Relaxed),
        vmmate_x86::jit::ic::STUB_INDEX_HITS.load(Ordering::Relaxed)
    );
    eprintln!(
        "vmmate-x86: process: guest faults {} host-resolved faults {} back-patched sites {} own SIGBUS handler {}",
        fault::GUEST_FAULTS.load(Ordering::Relaxed),
        fault::HOST_RESOLVED.load(Ordering::Relaxed),
        fault::BACKPATCHED.load(Ordering::Relaxed),
        if fault::own_handler_installed() {
            "on"
        } else {
            "off"
        }
    );
    eprintln!(
        "vmmate-x86: process: jitapp {} parked {} revived {} refused {} stale {} forgotten {} (by cause: flush, smc, other, evict {:?}) full {}",
        if vmmate_x86::jit::JITAPP_ON.load(Ordering::Relaxed) {
            "on"
        } else {
            "off"
        },
        vmmate_x86::jit::JITAPP_PARKED.load(Ordering::Relaxed),
        vmmate_x86::jit::JITAPP_REVIVED.load(Ordering::Relaxed),
        vmmate_x86::jit::JITAPP_REFUSED.load(Ordering::Relaxed),
        vmmate_x86::jit::JITAPP_STALE.load(Ordering::Relaxed),
        vmmate_x86::jit::JITAPP_FORGOTTEN.load(Ordering::Relaxed),
        vmmate_x86::jit::JITAPP_FORGOTTEN_BY
            .each_ref()
            .map(|c| c.load(Ordering::Relaxed)),
        vmmate_x86::jit::JITAPP_FULL.load(Ordering::Relaxed),
    );
    // TIER3: function units and state records (jit/unitrt.rs)
    eprintln!("{}", vmmate_x86::jit::unitrt::stats_line());
    if let Some(line) = vmmate_x86::jit::funcseed::stats_line() {
        eprintln!("vmmate-x86: process: {line}");
    }
    eprintln!(
        "vmmate-x86: process: code pages write-protected {} write faults {} given up {} untracked (table full) {} entry-checked blocks {} one-shot blocks {} cross-translator drops {} untracked translators {} (Wine's host protection: {})",
        vmmate_x86::jit::smc::PROTECTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::WRITE_FAULTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::GIVE_UPS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::TABLE_FULL.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::ENTRY_CHECKED.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::ONE_SHOT.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::CROSS_POSTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::REGISTRY_FULL.load(Ordering::Relaxed),
        if vmmate_x86::jit::smc::wine_prot_available() {
            "vmm_vm_host_prot"
        } else {
            "saved"
        }
    );
    eprintln!(
        "vmmate-x86: process: write faults of threads not ours {} drains {} queue full {} interpreted {} (VMMATE_X86_SMC_FOREIGN: {})",
        vmmate_x86::jit::smc::FOREIGN_FAULTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::FOREIGN_DRAINS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::FOREIGN_FULL.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::FOREIGN_STEPS.load(Ordering::Relaxed),
        if vmmate_x86::jit::smc::foreign_on() {
            "on"
        } else {
            "off"
        }
    );
    // audit B5: locked operations on operands across a 16-byte boundary, by boundary crossed
    let split = |k: usize| vmmate_x86::mem::SPLIT_LOCKS[k].load(Ordering::Relaxed);
    eprintln!(
        "vmmate-x86: process: split locks {} (across a 64-byte line {}, a 128-byte line {}, a 4 KiB page {}, a 16 KiB page {}) stopped {} timed out {} over the rate {} (VMMATE_X86_SPLIT_LOCK_RATE {}/s) native or outside a run {} barriers {} (threads gone {}, failed {})",
        split(vmmate_x86::mem::SPLIT_16),
        split(vmmate_x86::mem::SPLIT_LINE64),
        split(vmmate_x86::mem::SPLIT_LINE128),
        split(vmmate_x86::mem::SPLIT_PAGE4K),
        split(vmmate_x86::mem::SPLIT_PAGE16K),
        vmmate_x86::mem::SPLIT_STOPS.load(Ordering::Relaxed),
        vmmate_x86::mem::SPLIT_STOP_TIMEOUTS.load(Ordering::Relaxed),
        vmmate_x86::mem::SPLIT_RATE_CAPPED.load(Ordering::Relaxed),
        split_stop_rate(),
        vmmate_x86::mem::SPLIT_UNSTOPPED.load(Ordering::Relaxed),
        vmmate_x86::mem::SPLIT_ASYM_BARRIERS.load(Ordering::Relaxed),
        vmmate_x86::mem::SPLIT_ASYM_DEAD.load(Ordering::Relaxed),
        vmmate_x86::mem::SPLIT_ASYM_FAILS.load(Ordering::Relaxed),
    );
    // audit D4: hardware float traps taken in generated code (re-run in the interpreter) and
    // outside it (enables cleared in the context: native code, signal handlers)
    eprintln!(
        "vmmate-x86: process: fp traps in generated code {} outside it {} (VMMATE_X86_FP_EXCEPTIONS: {:?})",
        fault::FP_TRAPS.load(Ordering::Relaxed),
        fault::FP_TRAPS_HOST.load(Ordering::Relaxed),
        fp_exceptions()
    );
    // VMMATE_X86_UNTRACKED=1, why translated pages have no smc slot (10.56)
    eprintln!(
        "vmmate-x86: process: {} (VMMATE_X86_UNTRACKED)",
        vmmate_x86::jit::smc::why_summary()
    );
    // given-up pages (x86-emulator.md 10.51): CLFLUSH/CLFLUSHOPT lines dropped there, and with
    // VMMATE_X86_GIVENUP_CHECK=1 entry checks that found changed bytes and translations refused
    eprintln!(
        "vmmate-x86: process: given-up pages: lines flushed {} stale entries {} translations refused {} (entry check: {})",
        vmmate_x86::jit::FLUSHED_LINES.load(Ordering::Relaxed),
        vmmate_x86::jit::GIVEN_UP_STALE.load(Ordering::Relaxed),
        vmmate_x86::jit::GIVEN_UP_RETRIES.load(Ordering::Relaxed),
        match std::env::var("VMMATE_X86_GIVENUP_CHECK").as_deref() {
            Ok("1") => "on",
            Ok("all") if std::env::var("VMMATE_X86_GIVENUP_CHECK_INLINE").as_deref() == Ok("1") => {
                "every block, system-call stubs inline"
            }
            Ok("all") => "every block",
            _ => "off",
        }
    );
    // Pages the flag look-ahead protected before reading them, and translations
    // refused because a page it read was given up or left writable with no slot
    eprintln!(
        "vmmate-x86: process: flag look-ahead: pages protected {} translations refused {}",
        vmmate_x86::jit::AHEAD_PROTECTS.load(Ordering::Relaxed),
        vmmate_x86::jit::AHEAD_LOST.load(Ordering::Relaxed)
    );
    // tier-1 local regions (VMMATE_X86_REGION, docs/designs/x86-region-tier1.md)
    eprintln!(
        "vmmate-x86: process: regions {} paths {} guest instructions {} side exits {} off image {} no loop {}",
        vmmate_x86::jit::REGIONS.load(Ordering::Relaxed),
        vmmate_x86::jit::REGION_PATHS.load(Ordering::Relaxed),
        vmmate_x86::jit::REGION_INSTS.load(Ordering::Relaxed),
        vmmate_x86::jit::REGION_SIDE_EXITS.load(Ordering::Relaxed),
        vmmate_x86::jit::REGION_OFF_IMAGE.load(Ordering::Relaxed),
        vmmate_x86::jit::REGION_NO_LOOP.load(Ordering::Relaxed)
    );
    // fall-through superblocks (VMMATE_X86_FALLSB, VMMATE_X86_FALLSB_BACK,
    // docs/designs/x86-fallsb.md)
    eprintln!(
        "vmmate-x86: process: fallsb {} side exits {} back edges {} guest instructions {} steady stand-downs {} churn stand-downs {}",
        vmmate_x86::jit::FALLSB_BLOCKS.load(Ordering::Relaxed),
        vmmate_x86::jit::FALLSB_EXITS.load(Ordering::Relaxed),
        vmmate_x86::jit::FALLSB_BACK.load(Ordering::Relaxed),
        vmmate_x86::jit::FALLSB_INSTS.load(Ordering::Relaxed),
        vmmate_x86::jit::FALLSB_STEADY.load(Ordering::Relaxed),
        vmmate_x86::jit::FALLSB_CHURN.load(Ordering::Relaxed)
    );
    let pl = vmmate_x86::jit::prelock::summary();
    if !pl.is_empty() {
        eprintln!("{pl}");
    }
    // CALLINL (VMMATE_X86_CALLINL, its big leaves VMMATE_X86_CALLINL_BIG), CALLINL-U
    // (VMMATE_X86_CALLINL_UNIT), CALLINL-X87 (VMMATE_X86_CALLINL_X87), and J4 IC-CALLINL
    // (VMMATE_X86_IC_CALLINL); guard misses counted under VMMATE_X86_COUNT_IND
    eprintln!(
        "{}",
        callinl_stats_line(std::env::var("VMMATE_X86_COUNT_IND").as_deref() == Ok("1"))
    );
    // Stale-scan and block-spin diagnostics
    eprintln!(
        "vmmate-x86: process: stale scan: scans {} blocks compared {} stale blocks {} (current cache {}) longest scan {} us caches replaced {} retired code: from the table {} after a current entry {} held {} faults with no guest rip {} (older retired cache {}) (period: {}) | block spin {}",
        vmmate_x86::jit::stalescan::SCANS.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::COMPARED.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::FOUND.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::FOUND_CURRENT.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::MAX_US.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::REPLACED.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::RETIRED_TABLE.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::RETIRED_RING.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::RETIRED_HELD.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::NO_RIP.load(Ordering::Relaxed),
        vmmate_x86::jit::stalescan::NO_RIP_RETIRED.load(Ordering::Relaxed),
        stale_scan_ms().map_or("off".to_string(), |ms| format!("{ms} ms")),
        std::env::var("VMMATE_X86_BLOCK_SPIN").unwrap_or_else(|_| "0".into())
    );
    eprintln!(
        "vmmate-x86: process: {}",
        vmmate_x86::jit::spinwait::stats_line()
    );
    eprintln!(
        "vmmate-x86: process: remote-write code word {:#x} (untracked {})",
        vmmate_x86::jit::codeword::value(),
        vmmate_x86::jit::codeword::is_untracked() as u8
    );
    eprintln!(
        "vmmate-x86: process: alias pages of double-mapped code write-protected {} write faults {} lost write access restored {} scans {} table full {} (mapping hook: {})",
        vmmate_x86::jit::smc::ALIAS_PROTECTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::ALIAS_FAULTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::LOST_WRITES.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::ALIAS_SCANS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::ALIAS_FULL.load(Ordering::Relaxed),
        if MAP_HOOK.load(Ordering::Relaxed) {
            "on"
        } else {
            "off"
        }
    );
    // SMC fixes: how often each fix acts, and the host protection queries they make
    eprintln!(
        "vmmate-x86: process: smc fixes: null flushes {} (blocks dropped {}, largest {}; notifications at (0, 0) {}) partial flushes kept {} (host queries {}) given-up slots removed {} (views taken over {}, host queries {}) pages tracked again {}",
        vmmate_x86::jit::NULL_FLUSHES.load(Ordering::Relaxed),
        vmmate_x86::jit::NULL_FLUSH_BLOCKS.load(Ordering::Relaxed),
        vmmate_x86::jit::NULL_FLUSH_MAX.load(Ordering::Relaxed),
        vmmate_x86::jit::NULL_NOTIFIES.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::PARTIAL_KEPT.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::PARTIAL_QUERIES.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::GIVEN_UP_REMOVED.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::GIVEN_UP_TAKEN.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::GIVEN_UP_QUERIES.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::GIVE_UPS_UNDONE.load(Ordering::Relaxed)
    );
    eprintln!(
        "vmmate-x86: process: host changes {} ({} us, max {} us) invalidating {} code pages kept write-protected {} (busy {}) protected again {} (busy {}) prepares {} waits {} ({} us) kernel writes {} (host hook: {})",
        HOST_CALLS.load(Ordering::Relaxed),
        HOST_NS.load(Ordering::Relaxed) / 1000,
        HOST_MAX_NS.load(Ordering::Relaxed) / 1000,
        HOST_PUSHES.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::FILTERED.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::FILTER_BUSY.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::REPROTECTS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::REPROTECT_BUSY.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::PREP_CALLS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::PREP_WAITS.load(Ordering::Relaxed),
        vmmate_x86::jit::smc::PREP_WAIT_NS.load(Ordering::Relaxed) / 1000,
        KERNEL_WRITES.load(Ordering::Relaxed),
        if HOST_HOOK.load(Ordering::Relaxed) {
            "on"
        } else {
            "off"
        }
    );
    eprintln!(
        "vmmate-x86: process: stale in-emulator flags {} (suspend requests: {})",
        suspend::STALE_FLAG.load(Ordering::Relaxed),
        if suspend::hooked() {
            "Wine's hook"
        } else {
            "own handler"
        }
    );
    eprintln!(
        "vmmate-x86: process: execute-permission queries {} refused {} (checks {})",
        vmmate_x86::jit::exec::QUERIES.load(Ordering::Relaxed),
        vmmate_x86::jit::exec::REFUSED.load(Ordering::Relaxed),
        if vmmate_x86::jit::exec::enabled() {
            "on"
        } else {
            "off"
        }
    );
    // XLAT-LINK (docs/designs/x86-xlink.md): RINGFAULT's wraps, against the ring's pushes and
    // pops, which generated code counts only with VMMATE_X86_COUNT_IND=1
    eprintln!(
        "vmmate-x86: process: return ring pushes {} pops {} wraps {}",
        vmmate_x86::jit::ic::RING_PUSHES.load(Ordering::Relaxed),
        vmmate_x86::jit::ic::RING_POPS.load(Ordering::Relaxed),
        vmmate_x86::jit::RING_WRAPS.load(Ordering::Relaxed)
    );
    // Bound HeapAlloc/HeapFree calls served by vmmate-heap's leaves and those that
    // took the ordinary call (counted only with VMMATE_X86_COUNT_IND=1), and the sites bound
    eprintln!(
        "vmmate-x86: process: x64 heap binding {} sites {} hits {} misses {} disarms {}",
        if vmmate_x86::jit::native::X64_HEAP
            .get()
            .and_then(|h| h.leaves())
            .is_some()
        {
            "on"
        } else {
            "off"
        },
        vmmate_x86::jit::native::X64_HEAP_SITES.load(Ordering::Relaxed),
        vmmate_x86::jit::native::X64_HEAP_HITS.load(Ordering::Relaxed),
        vmmate_x86::jit::native::X64_HEAP_MISSES.load(Ordering::Relaxed),
        vmmate_x86::jit::native::X64_HEAP_DISARMS.load(Ordering::Relaxed)
    );
    eprintln!("{}", vmmate_x86::jit::x87_stats_line());
    if let Some(l) = lsus::stats_line() {
        eprintln!("vmmate-x86: {l}");
    }
    eprintln!("{}", vmmate_x86::jit::fp_stats_line());
    let sigs: Vec<String> = (0..32)
        .filter_map(|k| {
            let n = fault::HOOK_SIGNALS[k].load(Ordering::Relaxed);
            (n != 0).then(|| format!("sig{k}={n}"))
        })
        .collect();
    if !sigs.is_empty() {
        eprintln!("vmmate-x86: process: host signals {}", sigs.join(" "));
    }
    let t2 = vmmate_x86::jit::tier2_stats();
    eprintln!(
        "vmmate-x86: process: tier 2 regions {} deopts {} profile faults {}",
        t2.regions, t2.deopts, t2.profile_faults
    );
    print_tier2(&t2);
    print_helpers_and_profile();
}

/// Tier 2's summary lines, built from [`vmmate_x86::jit::Tier2Stats`] atomics alone (takes no
/// tier-2 locks, so the periodic reporter can call it without blocking on tier-2 compilation).
fn print_tier2_summary(t2: &vmmate_x86::jit::Tier2Stats) {
    use vmmate_x86::jit as tier2;
    if t2.regions == 0 && t2.refused == 0 {
        return;
    }
    eprintln!(
        "vmmate-x86: tier2: refused {} (before profiling {}) attempts {} profile {} ms ({} steps) compile {} ms lock {} ms guest-insts {} host-words {} records {} smc-deopts {} requeued {}",
        t2.refused,
        t2.pre_refused,
        t2.attempts,
        t2.profile_ns / 1_000_000,
        t2.profile_steps,
        t2.compile_ns / 1_000_000,
        t2.lock_ns / 1_000_000,
        t2.guest_insts,
        t2.host_words,
        t2.records,
        t2.smc_deopts,
        t2.requeued
    );
    let gu: Vec<String> = tier2::TIER2_GIVEUP_NAMES
        .iter()
        .zip(t2.given_up)
        .filter(|&(_, n)| n != 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    eprintln!(
        "vmmate-x86: tier2: profiles given up ({} steps, {} heat waits, {} over the budget): {}",
        t2.fail_steps,
        t2.heat_waits,
        t2.budget_refused,
        gu.join(", ")
    );
    // HOT-TIER stage B (VMMATE_X86_T2FUNC)
    eprintln!(
        "vmmate-x86: tier2: functions: {} counted ({} without a slot), {} asks, {} re-armed, {} counters patched out, {} call-outs, {} resumed, {} abandoned",
        t2.func_slots,
        t2.func_no_slot,
        t2.func_asks,
        t2.func_rearms,
        t2.func_patched,
        t2.func_callouts,
        t2.func_resumes,
        t2.func_abandoned
    );
    eprintln!(
        "vmmate-x86: tier2: x87: {} heads refused before profiling, {} hot-exit refusals, cut in the head's frame {} profiles ({} hits), in callees {} profiles ({} hits)",
        t2.pre_refused_x87,
        t2.hot_exit_x87,
        t2.x87_cut_root,
        t2.x87_cut_root_hits,
        t2.x87_cut_callee,
        t2.x87_cut_callee_hits
    );
}

/// Tier 2's whole account: what it refused and why, the time it spent profiling and compiling,
/// and with VMMATE_X86_TIER2_COUNT=1 its regions' entries and exits by kind.
fn print_tier2(t2: &vmmate_x86::jit::Tier2Stats) {
    use vmmate_x86::jit as tier2;
    if t2.regions == 0 && t2.refused == 0 {
        return;
    }
    print_tier2_summary(t2);
    for (why, n) in tier2::tier2_refusals().iter().take(12) {
        eprintln!("vmmate-x86: tier2: refused {n}: {why}");
    }
    let (tot, top) = tier2::tier2_counts(20);
    if tot[0] == 0 {
        return;
    }
    let kinds = |c: &[u64]| -> String {
        tier2::TIER2_COUNT_NAMES
            .iter()
            .zip(c)
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    eprintln!("vmmate-x86: tier2: counts: {}", kinds(&tot));
    for (h, n, w, c) in top {
        eprintln!(
            "vmmate-x86: tier2: region {h:#x} ({n} insts, {w} words): {}",
            kinds(&c)
        );
    }
}

/// The helper counters and the guest-instruction profile (process-wide tables; also printed
/// periodically with `VMMATE_X86_REPORT_EVERY`).
fn print_helpers_and_profile() {
    for l in vmmate_x86::jit::x87_splits_report(24) {
        eprintln!("{l}");
    }
    for (k, n) in vmmate_x86::jit::helper_profile().iter().take(12) {
        eprintln!("vmmate-x86: helper {k}: {n}");
    }
    if std::env::var_os("VMMATE_X86_PROFILE").is_some() {
        let n = std::env::var("VMMATE_X86_PROFILE_TOP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(40);
        let (total, other, unmapped, top) = vmmate_x86::jit::profile::report(n);
        eprintln!(
            "vmmate-x86: profile: {total} samples, {other} outside generated code, {unmapped} unmapped, {} in tier-2 regions",
            vmmate_x86::jit::profile::REGION_SAMPLES.load(Ordering::Relaxed)
        );
        for (key, n) in top {
            if key >> 63 != 0 {
                let pc = key & !(1 << 63);
                eprintln!(
                    "vmmate-x86: profile host {pc:#x} {n} {}",
                    vmmate_x86::jit::profile::host_symbol(pc)
                );
            } else if key >> 62 != 0 {
                let lr = key & !(1 << 62);
                eprintln!(
                    "vmmate-x86: profile caller {lr:#x} {n} {}",
                    vmmate_x86::jit::profile::host_symbol(lr)
                );
            } else if key >> 61 != 0 {
                eprintln!("vmmate-x86: profile region {:#x} {n}", key & !(1 << 61));
            } else {
                eprintln!("vmmate-x86: profile guest {key:#x} {n}");
            }
        }
    }
}

/// `VMMATE_X86_REPORT_EVERY=<ms>`: print the process-wide reports (native-export bindings or
/// census, helper counters, guest profile) every `ms` from a thread of their own, so processes
/// that are stopped rather than exiting (benchmarks, games) still report. Cumulative counts.
pub(crate) fn start_periodic_reports() {
    let Some(ms) = std::env::var("VMMATE_X86_REPORT_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
    else {
        return;
    };
    // one reporter per process (both the x64 and the WoW64 init start it)
    static STARTED: std::sync::Once = std::sync::Once::new();
    let mut first = false;
    STARTED.call_once(|| first = true);
    if !first {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("vmmate-x86-report".into())
        .spawn(move || {
            let mut k = 0u64;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(ms));
                k += 1;
                eprintln!(
                    "vmmate-x86: report {k} pid {} after {} ms",
                    std::process::id(),
                    k * ms
                );
                ndll::report();
                print_helpers_and_profile();
                print_tier2_summary(&vmmate_x86::jit::tier2_stats());
            }
        });
}

/// Print every live thread's counters (`ProcessTerm`).
///
/// # Safety
/// None (reads counters racily for reporting).
pub unsafe extern "C" fn unix_process_term(_: *mut c_void) -> u32 {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    #[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
    {
        pgodump::dump();
        ndll::pgo_dump_provider();
    }
    vmmate_x86::jit::coverage::write(true);
    vmmate_x86::jit::tcdry::finish();
    vmmate_x86::jit::tc_finish();
    vmmate_x86::jit::hostscan::report();
    if vmmate_x86::jit::lockprof::on() {
        eprintln!("{}", vmmate_x86::jit::lockprof::line());
    }
    if PROC.stats.load(Ordering::Relaxed)
        || std::env::var_os("VMMATE_X86_NDLL_STATS").is_some()
        || std::env::var_os("VMMATE_X86_NDLL_CENSUS").is_some()
    {
        ndll::report();
    }
    if PROC.stats.load(Ordering::Relaxed) {
        for &t in PROC.threads.lock().unwrap().iter() {
            // SAFETY: registered threads are alive until unix_thread_term.
            report(unsafe { &*(t as *const XtThread) });
        }
    }
    0
}

/// Run guest code from `t.cpu` until it reaches native code or must raise an exception.
///
/// # Safety
/// `t` is the calling thread's [`XtThread`]; guest memory is the process's.
pub unsafe extern "C" fn xt_run(t: *mut XtThread) -> u64 {
    // SAFETY: caller's contract.
    let t = unsafe { &mut *t };
    let from_native = t.cpu.bits32 == 0 && !std::mem::take(&mut t.fp_ctx);
    if from_native {
        // from ARM64EC code, which shares MXCSR's flags as FPSR (Windows' ARM64EC contract:
        // `_clearfp` / `fesetexceptflag` in a native CRT): the guest sees its writes. FPSR
        // holds the guest's flags whenever native code runs (every exit syncs it; generated
        // code that left for good through an inline RET kept it current), so this changes
        // nothing when no native code touched them. Not after a context load: its MXCSR is
        // the guest's. (Flags that unix-side code raises during a system call are not
        // restored by Wine's dispatcher and reach the guest here too, as they already did
        // through inline calls: x86-emulator.md 10.14.)
        vmmate_x86::interp::mxcsr_from_fpsr(&mut t.cpu);
    }
    let fpcr = t.cpu.bits32 == 0 && native_fpcr();
    if fpcr {
        // ... and MXCSR's controls as FPCR's RMode, FZ and FZ16 (`_controlfp`,
        // `fesetround`): the guest sees what native code changed (it ran under the guest's,
        // left below), and the emulator's own code runs under the host default. After a
        // context load the context's MXCSR stands.
        vmmate_x86::interp::fpcr_enter(&mut t.cpu, from_native);
    }
    // SAFETY: this fn's contract: `t` is the calling thread's state; guest memory is the process's
    let r = unsafe { xt_run_inner(t) };
    if t.cpu.bits32 == 0 {
        // into native code (or the PE side): FPSR carries every MXCSR flag the guest holds
        vmmate_x86::interp::sync_fpsr(&t.cpu);
    }
    if fpcr {
        // ... and FPCR its controls, as on an inline call
        vmmate_x86::interp::fpcr_leave(&mut t.cpu);
    }
    r
}

/// [`xt_run`] without the MXCSR hand-over.
unsafe fn xt_run_inner(t: &mut XtThread) -> u64 {
    // inside the emulator (CpuState::pending byte 1; nested runs keep the outer one's), from
    // the first line: a suspension anywhere in here (host-runtime code that allocates) waits
    // for a block entry or the end of the run, never runs Wine's handler on top of it
    let outer = t.cpu.pending_byte(1);
    if outer != 0 {
        // Every way out of generated code into native code clears the flag,
        // so an entry (always from native code) should find it clear
        suspend::STALE_FLAG.fetch_add(1, Ordering::Relaxed);
        debug_assert!(false, "stale in-emulator flag at rip {:#x}", t.cpu.rip);
    }
    t.cpu.set_pending_byte(1, 1);
    // (the PE side's "state is ours" mark: not while emulating, whose own flag covers it, and
    // not while generated code calls native code inline, which must be suspended directly)
    let owned = t.cpu.pending_byte(vmmate_x86::state::PENDING_OWNED);
    t.cpu.set_pending_byte(vmmate_x86::state::PENDING_OWNED, 0);
    if outer != 0 && trace() {
        eprintln!(
            "vmmate-x86: entered the emulator with a stale in-emulator flag (rip {:#x})",
            t.cpu.rip
        );
    }
    // SAFETY: as `xt_run_inner`'s contract (the calling thread's state, the process's guest memory)
    let r = unsafe { run_body(t) };
    t.cpu
        .set_pending_byte(vmmate_x86::state::PENDING_OWNED, owned);
    t.cpu.set_pending_byte(1, outer);
    // (in the PE run loop, OWNED: leave_owned serves it and emulates again if a context was
    // set; serving here would let the PE side act on an exit the new context replaced)
    if outer == 0 && owned == 0 && t.cpu.pending_byte(0) == 1 {
        // a suspend request deferred while emulating, not yet served at a block entry (the
        // guest left the emulator first): serve it now, or the suspender waits until this
        // thread happens to enter the emulator again (.NET shutdown hung on that)
        suspend::serve(t);
    }
    r
}

/// [`xt_run_inner`] inside the in-emulator flag.
unsafe fn run_body(t: &mut XtThread) -> u64 {
    if t.fresh {
        // a remote write (a debugger's new code) may have bumped the PEB counter while no
        // thread ran emulated code; the translations of the old code must go before this
        // thread runs any (kernel32:debugger's debug-service subtest ran a stale `ret`)
        t.fresh = false;
        remote_code_check(t);
    }
    if suspend::cross_pending(t) {
        suspend::cross_take(t);
        remote_code_check(t);
        t.exit = XT_YIELD;
        return XT_YIELD;
    }
    t.counters.runs += 1;
    if t.cpu.bits32 == 0 {
        vmmate_bstats::unix::add(vmmate_bstats::col::EC64, 1);
    }
    let timing = PROC.stats.load(Ordering::Relaxed);
    let t0 = if timing { now_ns() } else { 0 };
    if timing && t.counters.last_exit != 0 {
        t.counters.ns_native += t0 - t.counters.last_exit;
    }
    // SAFETY: as `xt_run`'s contract (the calling thread's state, the process's guest memory)
    let r = unsafe { run_inner(t) };
    if timing {
        let t1 = now_ns();
        t.counters.ns_emulated += t1 - t0;
        t.counters.last_exit = t1;
    }
    r
}

/// Code changes made by another process (a debugger's breakpoints): its ntdll (engine patch
/// arm64/0019) bumps a counter in this process's 64-bit PEB (`SpareUlongs[1]`, offset 0x348)
/// and suspends and resumes the process; the first thread to see the new count here drops
/// every translation (code written from outside is rare: no ranges are kept).
fn remote_code_check(t: &XtThread) {
    if suspend::XPROC_TRACE.load(Ordering::Relaxed) {
        eprintln!(
            "vmmate-x86: xproc pid {} yield rip {:#x}",
            std::process::id(),
            t.cpu.rip
        );
    }
    static SEEN: AtomicU32 = AtomicU32::new(0);
    // the 64-bit TEB: GS for x64; for i386 the 32-bit TEB is 0x2000 above it (WowTebOffset)
    let teb = if t.cpu.bits32 != 0 {
        t.cpu.fs_base.wrapping_sub(0x2000)
    } else {
        t.cpu.gs_base
    };
    if teb == 0 || !vmmate_x86::jit::code_readable(teb + 0x60) {
        return;
    }
    // SAFETY: the TEB is mapped (checked readable); its PEB pointer is the process's PEB.
    let peb = unsafe { std::ptr::read_volatile((teb + 0x60) as *const u64) };
    if peb == 0 || !vmmate_x86::jit::code_readable(peb + 0x348) {
        return;
    }
    // SAFETY: as above (the PEB is mapped for the life of the process).
    let n = unsafe { std::ptr::read_volatile((peb + 0x348) as *const u32) };
    if SEEN.load(Ordering::Acquire) == n {
        return;
    }
    REMOTE_FLUSHES.fetch_add(1, Ordering::Relaxed);
    let mut dropped = false;
    for j in [JIT.get(), wow::JIT32.get()].into_iter().flatten() {
        dropped |= j.lock().invalidate(0, u64::MAX);
    }
    // only now: a thread that sees the count first must not run code of the old count while
    // this one still drops it (two threads may both drop: harmless)
    SEEN.store(n, Ordering::Release);
    if dropped {
        kick_threads();
    }
}

/// Wine's protection hook (engine patch arm64/0019, `__wine_set_emulator_protect_hook`):
/// another process changed protection here (VirtualProtectEx, run as a system APC, which no
/// PE-side notification reports; ntdll leaves out changes that keep X and drop W, and its own
/// write retry's). The range's translations must go and its pages be tracked afresh: a page
/// made writable behind the self-modifying-code tracker would otherwise keep stale code
/// running. The APC may run inside a signal handler, so this only records the range, rounded
/// out to host pages (the host protection changed for the whole host page);
/// the next run loop applies it under the lock (`jit::deferred`). A debugger's or patcher's
/// write that follows suspends the process, so every thread passes a run loop before it runs
/// the new code.
extern "C" fn protect_hook(addr: *mut c_void, size: usize, _old: u32, _new: u32) {
    let ps = vmmate_x86::jit::smc::page_size();
    let lo = addr as u64 & !(ps - 1);
    let hi = (addr as u64)
        .saturating_add(size as u64)
        .saturating_add(ps - 1)
        & !(ps - 1);
    vmmate_x86::jit::deferred::push(lo, hi - lo);
}

/// The engine's mapping hook is registered (`VMMATE_X86_STATS`).
static MAP_HOOK: AtomicBool = AtomicBool::new(false);

/// The engine's host hook is registered (`__wine_set_emulator_host_hook2`, engine patch
/// arm64ec/0022, emu-12): every host protection or contents change Wine makes in this process reaches
/// [`host_hook`] (the PE-side commit flush stays as a second line, emu-12b: [`flush_range`]).
pub(crate) static HOST_HOOK: AtomicBool = AtomicBool::new(false);
/// Host hook calls, and those that queued an invalidation (`VMMATE_X86_STATS`).
pub static HOST_CALLS: AtomicU64 = AtomicU64::new(0);
pub static HOST_PUSHES: AtomicU64 = AtomicU64::new(0);
/// Time spent in [`host_hook`] (ns, `VMMATE_X86_STATS`).
pub static HOST_NS: AtomicU64 = AtomicU64::new(0);
/// The longest host hook call (`VMMATE_X86_STATS`).
pub static HOST_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// Kernel writes announced into ranges with tracked code (`VMMATE_X86_STATS`).
pub static KERNEL_WRITES: AtomicU64 = AtomicU64::new(0);

/// `what` bits of the host hook (engine patches arm64ec/0022 and 0091, virtual.c).
const VMM_HOST_WRITABLE: u32 = 1;
const VMM_HOST_CONTENTS: u32 = 2;
const VMM_HOST_RETRY: u32 = 4;
const VMM_HOST_BEGIN: u32 = 8;
const VMM_HOST_PAGE: u32 = 16;
const VMM_HOST_FILTERED: u32 = 32;
const VMM_HOST_KERNEL_WRITE: u32 = 64;
const VMM_HOST_PREPARE: u32 = 128;

/// Wine's host hook (engine patch arm64ec/0022, `__wine_set_emulator_host_hook2`), from inside
/// Wine whoever caused the change (this process's threads in any architecture, Wine's unix
/// side, a system APC run for another process, native arm64 ones included):
/// - `VMM_HOST_BEGIN`, then `VMM_HOST_PAGE` per host page (`prot`: the protection it is about
///   to get; returns the one to apply): `mprotect_range` asks before it applies protections
///   (`smc::host_filter_begin`/`host_filter_page`, emu-12b): a page we keep write-protected
///   for self-modifying-code tracking never gets write access on the host, so no write from
///   any thread changes its code unseen (emu-11: V8's commit of a pooled code page).
/// - The closing call: `VMM_HOST_FILTERED` (the filter ran: the table is released) or, without
///   it, `VMM_HOST_WRITABLE` (some page got write access: `smc::host_writable` re-protects
///   tracked pages that did and has their translations invalidated); `VMM_HOST_CONTENTS`
///   (reset, decommit, unmap) and `VMM_HOST_RETRY` (a remote write's retry, engine patch
///   arm64/0019: the page stays writable) invalidate.
/// - `VMM_HOST_KERNEL_WRITE`: the kernel is about to write the range (a read or receive into a
///   guest buffer, a server reply, a cross-process read; no virtual mutex held): tracked pages
///   there get their protection back and lose their translations first
///   (`smc::before_kernel_write`), else the system call failed with EFAULT.
/// - `VMM_HOST_PREPARE` (engine patch arm64ec/0091): NtProtectVirtualMemory or a
///   commit is about to take the virtual mutex (no lock held): a range with tracked code waits for a
///   busy table here, holding nothing (`smc::host_prepare`), since the filter under the mutex only
///   tries the table's lock.
///
/// Invalidations are deferred (`jit::deferred`): every thread's next run loop applies them
/// before it runs guest code (the caller's own thread too: it is in a system call now),
/// counted in the K5.9 code word until then. All but `VMM_HOST_KERNEL_WRITE` run with Wine's
/// virtual mutex held, possibly in a signal handler: no waiting, no allocation.
extern "C" fn host_hook(addr: *mut c_void, size: usize, what: u32, prot: u32) -> u32 {
    use vmmate_x86::jit::smc;
    if what & VMM_HOST_PAGE != 0 {
        return smc::host_filter_page(addr as u64, prot as i32) as u32;
    }
    if what & VMM_HOST_PREPARE != 0 {
        let ps = smc::page_size();
        let lo = addr as u64 & !(ps - 1);
        let hi = (addr as u64)
            .saturating_add(size as u64)
            .saturating_add(ps - 1)
            & !(ps - 1);
        smc::host_prepare(lo, hi);
        return 0;
    }
    HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    // (mach_absolute_time: async-signal-safe; only with VMMATE_X86_STATS)
    let t0 = PROC
        .stats
        .load(Ordering::Relaxed)
        .then(std::time::Instant::now);
    let ps = smc::page_size();
    let lo = addr as u64 & !(ps - 1);
    let hi = (addr as u64)
        .saturating_add(size as u64)
        .saturating_add(ps - 1)
        & !(ps - 1);
    let mut ret = 0;
    let push = if what & VMM_HOST_BEGIN != 0 {
        ret = smc::host_filter_begin(lo, hi);
        false
    } else if what & VMM_HOST_KERNEL_WRITE != 0 {
        if smc::host_change_matters(lo, hi, false) {
            KERNEL_WRITES.fetch_add(1, Ordering::Relaxed);
            smc::before_kernel_write(addr as u64, size as u64);
        }
        false
    } else if what & VMM_HOST_FILTERED != 0 {
        // every page went through the filter with the table held: nothing writable to find
        smc::host_filter_end();
        false
    } else if what & VMM_HOST_CONTENTS != 0 {
        // the old bytes may be gone: their translations go
        smc::host_change_matters(lo, hi, true)
    } else if what & VMM_HOST_RETRY != 0 {
        // a remote write's retry (engine patch arm64/0019) needs the page writable until the
        // wineserver's write lands: not protected again, its translations go
        smc::host_change_matters(lo, hi, false)
    } else if what & VMM_HOST_WRITABLE != 0 {
        // the filter did not run (busy, or a page joined the table meanwhile): write-protected
        // again, translations dropped
        smc::host_writable(lo, hi)
    } else {
        false
    };
    if push {
        HOST_PUSHES.fetch_add(1, Ordering::Relaxed);
        vmmate_x86::jit::deferred::push(lo, hi - lo);
    }
    if let Some(t0) = t0 {
        let ns = t0.elapsed().as_nanos() as u64;
        HOST_NS.fetch_add(ns, Ordering::Relaxed);
        HOST_MAX_NS.fetch_max(ns, Ordering::Relaxed);
    }
    ret
}

/// Wine's mapping hook (engine patches-arm64/0021, `__wine_set_emulator_map_hook`): this process
/// mapped a view of a section at `[addr, addr+size)` (NtMapViewOfSection[Ex], after it
/// succeeded, outside Wine's virtual mutex and never from a signal handler). If it is another
/// view of shared memory that holds translated code (.NET's W^X double mapping: a fresh
/// read-write view to write code that runs from the executable view), its pages are
/// write-protected so that writes through it drop that code (`jit::smc`).
extern "C" fn map_hook(addr: *mut c_void, size: usize) {
    if !vmmate_x86::jit::smc::aliases_active() || addr.is_null() || size == 0 {
        return;
    }
    let mut dropped = false;
    for j in [JIT.get(), wow::JIT32.get()].into_iter().flatten() {
        dropped |= j.lock().alias_refresh(addr as u64, size as u64);
    }
    if dropped {
        kick_threads();
    }
}

/// Register [`protect_hook`] (and [`map_hook`]) with the engine's ntdll.so (engines without
/// the hooks keep the PE-side notifications only).
pub(crate) fn install_protect_hook() {
    // cached now: the hook runs in signal handlers
    let _ = vmmate_x86::jit::smc::page_size();
    extern "C" fn kick_all() {
        kick_threads();
    }
    vmmate_x86::jit::deferred::KICK_ALL.store(kick_all as *const () as usize, Ordering::Release);
    type Hook = extern "C" fn(*mut c_void, usize, u32, u32);
    type SetHook = unsafe extern "C" fn(Option<Hook>) -> Option<Hook>;
    // SAFETY: dlsym of a C symbol whose signature engine patch arm64/0019 declares.
    unsafe {
        let f = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"__wine_set_emulator_protect_hook".as_ptr(),
        );
        if !f.is_null() {
            let set: SetHook = std::mem::transmute(f);
            set(Some(protect_hook));
        }
    }
    type HostHook = extern "C" fn(*mut c_void, usize, u32, u32) -> u32;
    type SetHostHook = unsafe extern "C" fn(Option<HostHook>) -> Option<HostHook>;
    // (VMMATE_X86_HOSTHOOK=0: not registered; commits fall back to the PE side's flush, other
    // re-protections go unseen as before emu-12. For A/B runs.)
    let f = if std::env::var("VMMATE_X86_HOSTHOOK").as_deref() == Ok("0") {
        std::ptr::null_mut()
    } else {
        vmmate_x86::jit::smc::ntdll_sym(c"__wine_set_emulator_host_hook2")
    };
    if !f.is_null() {
        // SAFETY: the C symbol with the signature engine patch arm64ec/0022 declares.
        unsafe {
            let set: SetHostHook = std::mem::transmute(f);
            set(Some(host_hook));
        }
        HOST_HOOK.store(true, Ordering::Release);
    }
    type MapHook = extern "C" fn(*mut c_void, usize);
    type SetMapHook = unsafe extern "C" fn(Option<MapHook>) -> Option<MapHook>;
    let f = vmmate_x86::jit::smc::ntdll_sym(c"__wine_set_emulator_map_hook");
    if !f.is_null() {
        // SAFETY: the C symbol with the signature engine patches-arm64/0021 declares.
        unsafe {
            let set: SetMapHook = std::mem::transmute(f);
            set(Some(map_hook));
        }
        MAP_HOOK.store(true, Ordering::Release);
    }
}

/// Translations were dropped: every other emulated thread of the process leaves generated code
/// at its next block entry and looks its code up again (a thread looping in a block that
/// branches to itself, such as a debuggee spinning on code its debugger rewrites, would
/// otherwise run the dropped translation forever: nothing it passes through is unlinked).
pub(crate) fn kick_threads() {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    for &t in PROC
        .threads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        // the caller too: it may return from native code into a dropped translation
        // SAFETY: registered threads are alive until unix_thread_term unregisters them
        // (under this lock).
        unsafe { CpuState::kick(&raw mut (*(t as *mut XtThread)).cpu) };
    }
}

/// Translations dropped for code written by another process ([`remote_code_check`]).
pub static REMOTE_FLUSHES: AtomicU64 = AtomicU64::new(0);

fn now_ns() -> u64 {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // SAFETY: plain libc call; 4 = CLOCK_UPTIME_RAW
    unsafe { clock_gettime_nsec_np(4) }
}

/// # Safety
/// As [`xt_run`].
unsafe fn run_inner(t: &mut XtThread) -> u64 {
    // SAFETY: the emulator belongs to this thread.
    let emu = unsafe { &mut *t.emu };
    if t.cpu.bits32 != 0 && ndll::active() {
        // i386: native system-DLL exports (docs/designs/native-dlls.md)
        ndll::first_run(t.cpu.rip);
        if let Some(v) = ndll::take_unbind() {
            for a in v {
                emu.unbind_native(a);
            }
        }
        if let Some(v) = ndll::take_pending() {
            for (a, native) in v {
                // T1/T0 inside generated code; T2 (an exit) in interpreter mode or when asked
                if !native.is_some_and(|n| emu.bind_native(a, n)) {
                    emu.add_exit(a);
                }
            }
        }
    }
    loop {
        // SAFETY: guest memory is mapped (the process's own).
        match unsafe { emu.run(&mut t.cpu) } {
            Exit::Boundary(_) if suspend::take_yield(t) => {
                suspend::cross_take(t);
                remote_code_check(t);
                t.exit = XT_YIELD;
                return XT_YIELD;
            }
            // a WoW64 thread in 64-bit code reaching an exit or native code: no 32-bit ABI
            // applies there (an execute fault, as for any non-x86 code)
            Exit::Boundary(a) if t.cpu.bits32 == vmmate_x86::state::WOW_CODE64 => {
                t.cpu.fault_addr = a;
                t.cpu.fault_info = vmmate_x86::state::fault::EXEC;
                return fault_exit(t, Fault::PageFault);
            }
            Exit::Boundary(a) if t.cpu.bits32 == 1 => {
                match ndll::dispatch(&mut t.cpu, &mut t.ndll, a) {
                    Some(true) => {
                        vmmate_bstats::unix::add(vmmate_bstats::col::T2, 1);
                        // a provider-owned export served under the trap flag (the only binding
                        // dispatch serves then): the trap after its return, as after a system call
                        if t.cpu.flags.rflags & vmmate_x86::state::fl::TF != 0 {
                            t.cpu.flags.rflags &= !vmmate_x86::state::fl::TF;
                            return fault_exit(t, Fault::SingleStep);
                        }
                    }
                    Some(false) => {
                        // the export's own x86 code: past its first instruction, then on
                        let tf = t.cpu.flags.rflags & vmmate_x86::state::fl::TF != 0;
                        // SAFETY: as above.
                        if let Err(f) = unsafe { interp::step(&mut t.cpu) } {
                            return fault_exit(t, f);
                        }
                        if tf {
                            // single-stepping: that instruction was the step
                            t.cpu.flags.rflags &= !vmmate_x86::state::fl::TF;
                            return fault_exit(t, Fault::SingleStep);
                        }
                    }
                    None => {
                        t.counters.native_exits += 1;
                        if let Some(c) = wow::exit_counter(a) {
                            vmmate_bstats::unix::add(c, 1);
                        }
                        t.exit = XT_NATIVE;
                        return XT_NATIVE;
                    }
                }
            }
            Exit::Boundary(_) => {
                t.counters.native_exits += 1;
                vmmate_bstats::unix::add(vmmate_bstats::col::X64EC, 1);
                t.exit = XT_NATIVE;
                return XT_NATIVE;
            }
            Exit::Fault(Fault::PageFault)
                if mem::is_kusd(t.cpu.fault_addr)
                    && t.cpu.fault_info
                        & (vmmate_x86::state::fault::WRITE | vmmate_x86::state::fault::EXEC)
                        == 0 =>
            {
                // KUSER_SHARED_DATA read at its Windows address: re-run the instruction in the
                // interpreter inside a guest-fault window, so reads see the relocated copy while
                // any write (e.g. RMW, XCHG, CMPXCHG, MOVS) or secondary fault becomes a guest
                // access violation with exact state instead of an uncaught host signal.
                t.counters.kusd_redirects += 1;
                // SAFETY: as above; `emu.run` just registered this thread in `jit::fault`.
                if let Err(f) = unsafe { vmmate_x86::jit::step_in_window(&mut t.cpu) } {
                    return fault_exit(t, f);
                }
            }
            Exit::Fault(f) => return fault_exit(t, f),
        }
    }
}

/// A float fault's record in the fields the PE side reads (pe/xtajit64.c and pe/wowcpu.c
/// raise_guest_exception, under `XT_FAULT_FP`): the address in `fault_addr`, the parameter
/// count and MxCsr in `fault_info`. Returns the status.
fn fp_record(cpu: &mut CpuState, r: vmmate_x86::fpx::Record) -> u64 {
    use vmmate_x86::state::fault;
    cpu.fault_addr = r.address;
    cpu.fault_info = fault::FP
        | (r.params as u64) << fault::FP_PARAMS_SHIFT
        | (r.mxcsr as u64) << fault::FP_MXCSR_SHIFT;
    r.status as u64
}

fn fault_exit(t: &mut XtThread, f: Fault) -> u64 {
    // a WoW64 thread faulting in 64-bit code: its exception is raised in 32-bit code's context
    // (the i386 one), and the context the handlers resume is 32-bit code's
    vmmate_x86::interp::leave_code64(&mut t.cpu);
    // `int 0x2d`, the debug service, as Windows and Wine's signal handlers treat it: in 64-bit
    // code the print/symbol services (rax 1, 3, 4, 5) are skipped silently with the byte after
    // the instruction; any other service is a breakpoint 3 bytes on with the service in
    // ExceptionInformation[0] (ntdll:exception test_debug_service)
    if f == Fault::SoftInt(0x2d) && t.cpu.bits32 == 0 && matches!(t.cpu.gpr[0], 1 | 3 | 4 | 5) {
        t.cpu.rip += 3;
        t.exit = XT_YIELD;
        return XT_YIELD;
    }
    t.counters.faults += 1;
    // a debugger may change code while this exception is reported: drain its cross-process
    // work at the next entry (a single-threaded debuggee gets no suspension signal); not for
    // the x64 system-call stubs' STATUS_EMULATION_SYSCALL, which is no exception to anyone
    if !matches!(f, Fault::Syscall | Fault::SoftInt(0x2e)) {
        suspend::cross_note();
    }
    t.exit = XT_FAULT;
    t.cpu.fault_info &= !vmmate_x86::state::fault::FP;
    t.exit_arg = match f {
        Fault::PageFault => match t.cpu.fault_info >> vmmate_x86::state::fault::STATUS_SHIFT {
            0 => STATUS_ACCESS_VIOLATION,
            code => code,
        },
        Fault::InvalidOpcode => STATUS_ILLEGAL_INSTRUCTION,
        Fault::DivideError => STATUS_INTEGER_DIVIDE_BY_ZERO,
        // the context continues after the breakpoint instruction, as a hardware trap leaves it
        // (a debugger's DBG_CONTINUE resumes there; the exception address is the instruction)
        Fault::Breakpoint => {
            t.cpu.rip += 1;
            t.cpu.fault_addr = 0; // ExceptionInformation[0]: BREAKPOINT_BREAK
            STATUS_BREAKPOINT
        }
        Fault::SoftInt(0x2d) => {
            t.cpu.rip += 3;
            t.cpu.fault_addr = if t.cpu.bits32 != 0 {
                t.cpu.gpr[0] & 0xffff_ffff
            } else {
                t.cpu.gpr[0]
            };
            STATUS_BREAKPOINT
        }
        // x64 system-call stubs (ntdll's x64 export thunks: `syscall`, or `int 2e` when
        // KUSER_SHARED_DATA.SystemCall says so): ntdll's ARM64EC dispatcher takes
        // STATUS_EMULATION_SYSCALL with the context after the instruction (its return point).
        Fault::Syscall | Fault::SoftInt(0x2e) => {
            t.cpu.rip += 2;
            STATUS_EMULATION_SYSCALL
        }
        Fault::SoftInt(0x29) => STATUS_STACK_BUFFER_OVERRUN,
        Fault::SoftInt(0x2c) => STATUS_ASSERTION_FAILURE,
        Fault::SoftInt(3) => {
            t.cpu.rip += 2;
            t.cpu.fault_addr = 0;
            STATUS_BREAKPOINT
        }
        // any other `int n`: the gate's privilege check faults (#GP with the vector as the
        // error code), which Windows reports as an access violation reading 0xffff...ffff
        // (ntdll:exception test_prot_fault: `int $0xff`)
        Fault::SoftInt(_) => {
            t.cpu.fault_addr = u64::MAX;
            t.cpu.fault_info = 0;
            STATUS_ACCESS_VIOLATION
        }
        // #GP: STATUS_PRIVILEGED_INSTRUCTION for an instruction user mode may not execute;
        // any other (a misaligned MOVAPS, CMPXCHG16B, LDMXCSR's reserved bits) an access
        // violation reading 0xffff...ffff (decode::gp_is_privileged)
        Fault::GeneralProtection => {
            let rip = t.cpu.rip;
            let privileged = vmmate_x86::jit::code_readable(rip) && {
                // SAFETY: code_readable checked the MAX_LEN bytes at rip
                let b = unsafe {
                    std::slice::from_raw_parts(rip as *const u8, vmmate_x86::decode::MAX_LEN)
                };
                vmmate_x86::decode::gp_is_privileged(b, t.cpu.bits32 != 0)
            };
            if privileged {
                STATUS_PRIVILEGED_INSTRUCTION
            } else {
                t.cpu.fault_addr = u64::MAX;
                t.cpu.fault_info = 0;
                STATUS_ACCESS_VIOLATION
            }
        }
        // the trap flag: the context is the next instruction's, TF cleared
        Fault::SingleStep => STATUS_SINGLE_STEP,
        // INTO with OF set: a trap, the context is the next instruction's, and so is
        // ExceptionAddress (pe/wowcpu.c raise_guest_exception), as Wine's i386 signal code
        // reports it: segv_handler sets ExceptionAddress to the signal's EIP for TRAP_x86_OFLOW
        // (wine-11.18 dlls/ntdll/unix/signal_i386.c:1957 and 1963), and the #OF frame holds
        // the address after the INTO. Wine 9.0 on an x86 host answers tests/winoracle/
        // intoprobe.c with addr=1 eip=1. Whether Windows reports the INTO itself is not
        // checked: that probe waits for a real-Windows oracle run (docs/designs/win-oracle.md).
        Fault::Overflow => STATUS_INTEGER_OVERFLOW,
        // BOUND: a fault, address and context at the instruction (the same handler, :1966)
        Fault::BoundRange => STATUS_ARRAY_BOUNDS_EXCEEDED,
        // #XM: a fault at the instruction, with the record vmmate_x86::fpx decides
        Fault::SimdFp => {
            let r = vmmate_x86::fpx::xm_record(t.cpu.mxcsr, t.cpu.rip, t.cpu.bits32 != 0);
            fp_record(&mut t.cpu, r)
        }
        // #MF: taken at the waiting instruction (the context's), raised at FIP
        Fault::X87Fp => {
            t.mf_raised = t.cpu.bits32 == 0;
            if t.mf_raised {
                t.x87_ctx.mf_raised();
            }
            let r = vmmate_x86::fpx::mf_record(
                t.cpu.x87_cw_sw,
                t.cpu.x87_fip,
                t.cpu.rip,
                t.cpu.bits32 != 0,
            );
            fp_record(&mut t.cpu, r)
        }
    };
    if std::env::var_os("VMMATE_X86_TRACE").is_some() {
        let bytes = if f == Fault::InvalidOpcode && vmmate_x86::jit::code_readable(t.cpu.rip) {
            // SAFETY: the page at rip is readable (checked).
            let b = unsafe { std::slice::from_raw_parts(t.cpu.rip as *const u8, 8) };
            format!(" bytes {b:02x?}")
        } else {
            String::new()
        };
        let blocks = vmmate_x86::jit::block_trace();
        if !blocks.is_empty() {
            let b: Vec<String> = blocks.iter().map(|a| format!("{a:#x}")).collect();
            eprintln!("vmmate-x86: last blocks {}", b.join(" "));
        }
        eprintln!(
            "vmmate-x86: fault {:?} at rip {:#x} addr {:#x} info {} rsp {:#x}{bytes}",
            f,
            t.cpu.rip,
            t.cpu.fault_addr,
            t.cpu.fault_info,
            t.cpu.gpr[reg::RSP]
        );
    }
    XT_FAULT
}

/// Fill an AMD64 `CONTEXT` from the guest state.
///
/// # Safety
/// `ctx` points at 0x4d0 writable bytes.
pub unsafe extern "C" fn xt_get_context(t: *mut XtThread, ctx: *mut u8) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let out = &mut *(ctx as *mut [u8; AMD64_CONTEXT_SIZE]);
        context_to_amd64(&(*t).cpu, out);
        // (Wine's ARM64EC context conversion drops them on the way to a debugger or handler:
        // only contexts the emulator itself hands out carry them)
        vmmate_x86::btcpu::debug_to_context(&(*t).dbg.load(), out, true);
    }
}

/// Load the guest state from an AMD64 `CONTEXT` (`BeginSimulation`, exception resume).
/// On the thread itself only: `fp_ctx` is a plain field its next [`xt_run`] reads.
///
/// Every context arriving here is ntdll's `ChpeV2CpuAreaInfo->ContextAmd64`, so the x87 state
/// stays the emulator's ([`context_from_arm64ec`]).
///
/// # Safety
/// `ctx` points at a full AMD64 `CONTEXT`.
pub unsafe extern "C" fn xt_set_context(t: *mut XtThread, ctx: *const u8) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let b = &*(ctx as *const [u8; AMD64_CONTEXT_SIZE]);
        let mf = std::mem::take(&mut (*t).mf_raised);
        context_from_arm64ec(&mut (*t).cpu, b, mf);
        if let Some(d) = vmmate_x86::btcpu::debug_from_context(b, true) {
            (*t).dbg.store(d);
        }
        // the context's MXCSR is the guest's, not what native code left in FPSR
        (*t).fp_ctx = true;
    }
}

/// X87-CTX (docs/designs/x86-x87-context.md): a thread's x87 environments handed to exception
/// handlers, the last [`X87Ctx::RING`] (nested exceptions each keep theirs; one unwound past is
/// never continued and ages out), and the #MF repeat count.
#[derive(Default)]
pub struct X87Ctx {
    ring: [X87Fill; X87Ctx::RING],
    seq: u64,
    /// An #MF was raised and no fill has claimed it yet: the next fill is its own dispatch.
    mf_fresh: bool,
    mf_fip: u64,
    mf_repeats: u32,
}

/// One filled context: its cookie, its address (a handler continues the context it was given;
/// a copy, or a dead frame's bytes at a later context, loads nothing) and whether it is the
/// dispatch of the thread's #MF.
#[derive(Default, Clone, Copy)]
struct X87Fill {
    cookie: u64,
    addr: u64,
    mf: bool,
}

impl X87Ctx {
    const RING: usize = 8;
    /// Continues of one #MF (same FIP, still pending) before the valve clears it.
    const MF_REPEATS: u32 = 4;

    /// A new cookie for the context at `addr`, never 0, remembered in the ring: a process salt
    /// (no stack garbage or earlier process matches it) mixed with a per-thread sequence.
    fn issue(&mut self, addr: u64) -> u64 {
        static SALT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let salt = *SALT.get_or_init(|| {
            use std::hash::{BuildHasher, Hasher};
            std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish()
        });
        self.seq += 1;
        let cookie = (salt ^ self.seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)).max(1);
        self.ring[self.seq as usize % Self::RING] = X87Fill {
            cookie,
            addr,
            mf: std::mem::take(&mut self.mf_fresh),
        };
        cookie
    }

    /// The thread raised #MF ([`fault_exit`]): the next fill is that exception's dispatch.
    fn mf_raised(&mut self) {
        self.mf_fresh = true;
    }

    /// The fill of `cookie` at `addr`, if this thread issued it and it is not taken yet (then
    /// retired): `Some(whether it was the #MF's dispatch)`.
    fn take(&mut self, cookie: u64, addr: u64) -> Option<bool> {
        let f = self
            .ring
            .iter_mut()
            .find(|f| f.cookie == cookie && f.addr == addr)?;
        let mf = f.mf;
        *f = X87Fill::default();
        Some(mf)
    }

    /// After a load: a handler that continues an #MF without clearing it (Wine's msvcrt SIGFPE
    /// filter; ARM64EC `_clearfp` never reaches the emulator) would fault forever, as on
    /// Windows. The [`Self::MF_REPEATS`]th continue at the same FIP clears it as FNCLEX does.
    /// Returns whether it did.
    fn mf_valve(&mut self, cpu: &mut vmmate_x86::CpuState) -> bool {
        if !vmmate_x86::fpx::x87_pending(cpu.x87_cw_sw) {
            self.mf_repeats = 0;
            return false;
        }
        if self.mf_fip == cpu.x87_fip {
            self.mf_repeats += 1;
        } else {
            (self.mf_fip, self.mf_repeats) = (cpu.x87_fip, 1);
        }
        if self.mf_repeats < Self::MF_REPEATS {
            return false;
        }
        self.mf_repeats = 0;
        cpu.x87_cw_sw &= 0x7f00_ffff;
        true
    }
}

/// X87-CTX: the x87 environment into an exception handler's x64 context, with a new cookie (PE
/// `ResetToConsistentState`, before any handler runs). Wine's `context_arm_to_x64` gave it zeros.
///
/// # Safety
/// `t` is the calling thread's state; `ctx` points at 0x4d0 writable bytes.
pub unsafe extern "C" fn xt_x87_ctx_fill(t: *mut XtThread, ctx: *mut u8) {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let t = &mut *t;
        let cookie = t.x87_ctx.issue(ctx as u64);
        vmmate_x86::btcpu::x87_env_to_context(
            &t.cpu,
            &mut *(ctx as *mut [u8; AMD64_CONTEXT_SIZE]),
            cookie,
        );
    }
}

/// X87-CTX: the x87 environment into a context `RtlCaptureContext` fills (Wine's ARM64EC
/// `capture_context` wrote CW 0x27f and SW 0), without a cookie: RtlRaiseException dispatches
/// such a context to the handlers directly, and RtlUnwindEx captures into a handler's own
/// context, which must then load nothing.
///
/// # Safety
/// `t` is the calling thread's state; `ctx` points at 0x4d0 writable bytes.
pub unsafe extern "C" fn xt_x87_ctx_capture(t: *mut XtThread, ctx: *mut u8) {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        vmmate_x86::btcpu::x87_env_to_context(
            &(*t).cpu,
            &mut *(ctx as *mut [u8; AMD64_CONTEXT_SIZE]),
            0,
        );
    }
}

/// X87-CTX: a continued context's x87 environment, as the handler left it, when it carries a
/// cookie this thread issued ([`xt_x87_ctx_fill`]); Wine's ARM64EC `NtContinue` and
/// `NtContinueEx` call it (engine patch arm64ec x87-context) before converting the context,
/// which drops these bytes. For the #MF's own context, the handler's status word replaces the
/// #MF clear of [`xt_set_context`], and only those loads count for [`X87Ctx::mf_valve`] (an
/// AV continued at one FIP while an x87 exception is pending is not a repeat). A nested
/// exception's continue still takes `mf_raised` in `xt_set_context` (its FNCLEX-style clear runs
/// inside the outer handler; the end state is the same whether that handler continues or
/// unwinds).
///
/// # Safety
/// `t` is the calling thread's state; `ctx` points at a full AMD64 `CONTEXT`.
pub unsafe extern "C" fn xt_x87_ctx_load(t: *mut XtThread, ctx: *const u8) {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let t = &mut *t;
        let b = &*(ctx as *const [u8; AMD64_CONTEXT_SIZE]);
        let Some(cookie) = vmmate_x86::btcpu::x87_env_cookie(b) else {
            return;
        };
        let Some(mf) = t.x87_ctx.take(cookie, ctx as u64) else {
            return;
        };
        vmmate_x86::btcpu::x87_env_from_context(&mut t.cpu, b);
        if !mf {
            return;
        }
        t.mf_raised = false;
        if t.x87_ctx.mf_valve(&mut t.cpu) {
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "vmmate-x86: x87: #MF at fip {:#x} continued {} times without a clear: cleared as FNCLEX",
                    t.cpu.x87_fip,
                    X87Ctx::MF_REPEATS
                );
            }
        }
    }
}

/// Instruction-cache flushes Wine reported (process-wide), and those that dropped translations
/// (`VMMATE_X86_LOCKPROF_EVERY` prints them).
static FLUSHES: AtomicU64 = AtomicU64::new(0);
static FLUSH_DROPS: AtomicU64 = AtomicU64::new(0);
/// Flushes decided without the translation lock ([`flush_fast`]).
static FLUSH_FAST_OUTS: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_X86_FLUSH_FAST=1`: a flush asks [`SharedJit::flush_may_matter`] before it takes the
/// translation lock (off until its FFXIV screen, NOT READY in all-on-switches.md).
fn flush_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_FLUSH_FAST").as_deref() == Ok("1"))
}

/// Guest code in `[addr, addr+size)` may have changed: drop its translations (one cache per
/// process; other threads' generated code is unlinked from them, not freed).
///
/// # Safety
/// `t` is the calling thread's [`XtThread`] or null.
pub unsafe extern "C" fn xt_flush(t: *mut XtThread, range: *const u64) {
    // SAFETY: range points at (addr, size) (a commit or reset that cannot touch translations:
    // nothing to do, and no translation lock taken)
    let Some((a, n)) = (unsafe { flush_range(range) }) else {
        return;
    };
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    if suspend::XPROC_TRACE.load(Ordering::Relaxed) {
        eprintln!(
            "vmmate-x86: xproc pid {} flush {a:#x} +{n:#x}",
            std::process::id()
        );
    }
    FLUSHES.fetch_add(1, Ordering::Relaxed);
    let _s = vmmate_x86::jit::lockprof::Site::new(vmmate_x86::jit::lockprof::INVAL);
    if let Some(j) = JIT.get()
        && (!flush_fast() || j.flush_may_matter(a, n) || {
            FLUSH_FAST_OUTS.fetch_add(1, Ordering::Relaxed);
            false
        })
        && j.lock().invalidate_flush(a, n)
    {
        FLUSH_DROPS.fetch_add(1, Ordering::Relaxed);
        kick_threads();
    }
    if !t.is_null() {
        // SAFETY: as above.
        unsafe { (*t).counters.flushes += 1 };
    }
}

/// `XT_FLUSH_IF_CODE` (pe/xtajit_abi.h): bit 63 of a flush's size marks a commit or reset
/// (`NotifyMemoryAlloc`: Wine applies the protection again, which lifts the write protection of
/// self-modifying-code tracking without a fault; emu-11), dropped only where the range may hold
/// translations ([`vmmate_x86::jit::smc::commit_may_matter`]).
pub(crate) const FLUSH_IF_CODE: u64 = 1 << 63;

/// The (addr, size) of a flush request; None for a commit or reset that cannot touch any
/// translation (most commits: heap growth, stacks, data; decided without the translation lock).
/// `FlushInstructionCache(process, NULL, 0)` is the whole process: the PE sides send it as
/// (0, `XT_FLUSH_ALL`) ([`vmmate_x86::jit::flush_request`]). A notification's
/// (NULL, 0) and a commit or reset of (NULL, 0) stay the empty range they name.
///
/// # Safety
/// `range` points at (addr, size).
pub(crate) unsafe fn flush_range(range: *const u64) -> Option<(u64, u64)> {
    // SAFETY: caller's contract.
    let (a, n) = unsafe { (*range, *range.add(1)) };
    if n & FLUSH_IF_CODE == 0 {
        return Some(vmmate_x86::jit::flush_request(a, n));
    }
    let n = n & !FLUSH_IF_CODE;
    // (emu-12b: kept with the engine's host hook, which filters the commit's protection inside
    // Wine: the x64_smc commit race still lost a version about once in 15 runs at 16 KiB pages
    // without it, root cause open; the flush drops the range's translations after the commit)
    vmmate_x86::jit::smc::commit_may_matter(a, n).then_some((a, n))
}

/// `[addr, addr+size)` is about to be written by the kernel (NtReadFile into a guest buffer):
/// release write-protected code pages there (`vmmate_x86::jit::smc`).
///
/// # Safety
/// `range` points at (addr, size).
pub unsafe extern "C" fn xt_unprotect(_t: *mut XtThread, range: *const u64) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    let (a, n) = unsafe { (*range, *range.add(1)) };
    vmmate_x86::jit::smc::before_kernel_write(a, n);
}

/// The PE side is about to leave the emulator's own code (native code, an exception) with a
/// suspension deferred there (`CpuState::pending` byte 0 = 1): deliver it now, at the guest
/// state in `t` (a context set meanwhile changes it; the PE side then emulates again).
///
/// # Safety
/// `t` is the calling thread's [`XtThread`].
pub unsafe extern "C" fn xt_serve(t: *mut XtThread, _unused: *const u64) -> u64 {
    // SAFETY: caller's contract.
    unsafe {
        (*t).ctx_changed = false;
        suspend::serve(&mut *t);
        // 1: a context was set (emulate again from it); 0: deliver the exit as it was
        std::mem::take(&mut (*t).ctx_changed) as u64
    }
}

unsafe extern "C" fn unix_run(args: *mut c_void) -> u32 {
    // SAFETY: args is the caller's XtThread.
    unsafe { xt_run(args as *mut XtThread) as u32 }
}

unsafe extern "C" fn unix_flush(args: *mut c_void) -> u32 {
    // SAFETY: args = [thread, addr, size].
    unsafe {
        let a = args as *const u64;
        xt_flush(*a as *mut XtThread, a.add(1));
    }
    0
}

type UnixFn = unsafe extern "C" fn(*mut c_void) -> u32;

/// Wine's unix-call table (`__wine_unix_call_funcs`), indexed by `enum xt_unix_call` in
/// `pe/xtajit_abi.h`.
#[unsafe(no_mangle)]
#[allow(
    non_upper_case_globals,
    reason = "the symbol name Wine's unix-call loader looks up"
)]
pub static __wine_unix_call_funcs: [UnixFn; 10] = [
    unix_process_init,
    unix_thread_init,
    unix_thread_term,
    unix_run,
    unix_flush,
    unix_process_term,
    // i386 (WoW64, xtajit.dll)
    wow::unix_wow_process_init,
    wow::unix_wow_thread_init,
    wow::unix_wow_process_term,
    unix_thread_term_leak,
];

#[cfg(test)]
mod tests {
    /// ZEROIDIOM and INTFAST with the Config the engine builds (config_from_env: NZCV
    /// carrier, FLAGS2, STATEMAP, YWB, the MMX levers, units and every other default-on
    /// switch): XOR/SUB r,r at every width, PXOR/PSUB x,x and DIV/IDIV r/m32 and r/m64 at their
    /// edges end in the interpreter's state, flags included where the last writer defines them,
    /// and so with ZEROIDIOM and INTFAST killed; and the 8/16-bit and AH..BH forms NARROW lowers
    /// with their flags dead (partial_reg_8_16). x64.
    #[test]
    fn engine_config_zero_idiom_and_div_match_the_interpreter() {
        use vmmate_x86::Mode;
        use vmmate_x86::testkit::{self, Case, Rng};
        vmmate_x86::jit::fault::install_guest_faults();
        let _g = testkit::lock();
        let engine = super::config_from_env();
        assert!(
            std::env::var_os("VMMATE_X86_ZEROIDIOM").is_some() || engine.zero_idiom,
            "ZEROIDIOM unset: on"
        );
        assert!(
            std::env::var_os("VMMATE_X86_NARROW").is_some() || engine.narrow_fast,
            "NARROW unset: on"
        );
        let killed = vmmate_x86::jit::Config {
            zero_idiom: false,
            int_fast: false,
            ..engine
        };
        let mut failures = Vec::new();
        for (n, &(body, flags)) in [
            ("cmp %r8,%r9\nxor %al,%al", 0x8d5u64),
            ("add %r8,%r9\nsub %ah,%ah", 0x8d5),
            ("inc %r10b\nxor %r9w,%r9w", 0x8d5),
            (
                "cmp %r8,%r9\nsub %edx,%edx\nsetz %r13b\nadc $3,%r14\nxor %rcx,%rcx",
                0x8d5,
            ),
            (
                "shl $3,%r11\nxor %bh,%bh\nsetp %r12b\nsbb %r12,%r13\nsub %sil,%sil",
                0x8d5,
            ),
            (
                "paddd %xmm1,%xmm2\npxor %xmm2,%xmm2\nxorps %xmm3,%xmm3\npsubq %xmm4,%xmm4",
                0,
            ),
            (
                "vpxor %xmm5,%xmm5,%xmm5\npcmpgtb %xmm6,%xmm6\nvxorps %ymm7,%ymm7,%ymm7",
                0,
            ),
            (
                "xor %edx,%edx\ndivl %ecx\nmov %ebx,%eax\ncltd\nidivl %ecx",
                0,
            ),
            ("mov $0x80000000,%eax\ncltd\nmov $-1,%ecx\nidivl %ecx", 0),
            ("mov $-1,%edx\nmov $5,%eax\nmov $-3,%ecx\nidivl %ecx", 0),
            ("or $1,%ecx\nmov %ecx,%edx\nshr $1,%edx\ndivl (%rsi)", 0),
            ("cqto\nidivq %rcx\nxor %edx,%edx\ndivq 8(%rsi)", 0),
            (
                "movabs $0x8000000000000000,%rax\ncqto\nmov $-1,%rcx\nidivq %rcx",
                0,
            ),
            ("or $1,%rcx\nmov %rcx,%rdx\nshr $1,%rdx\ndivq %rcx", 0),
            ("mov %rcx,%rdx\ndivq %rcx", 0),
            ("cltd\nxor %ecx,%ecx\nidivl %ecx", 0),
            (
                "cmp %r8,%r9\nsub %r10,%r10\nsetz %r13b\nsetp %r14b\nseta %r15b\nsub %ecx,%ecx",
                0x8d5,
            ),
            (
                "add %r8,%r9\nsub %dx,%dx\npushf\npop %r12\nsub %bl,%bl\njnz 1f\nadc $3,%r14\n1:",
                0x8d5,
            ),
            (
                "shl $3,%r11\nsub %bh,%bh\ncmovnz %r8,%r9\nsbb %r12,%r13\nsub %r9d,%r9d",
                0x8d5,
            ),
            (
                "or $1,%ebx\nbsf %ebx,%ecx\nbsr %rbx,%rdx\nbt %ecx,%eax\nadc $0,%edx\nor $3,%ecx\nbsr %cx,%cx\nsetz %r8b",
                0x8d5,
            ),
            (
                "xor %ebx,%ebx\nbsf %rbx,%rbx\nsetz %r8b\nmov $63,%ecx\nbts %rcx,%rax\nbtc %ecx,%edx\nbt %ecx,%edx\nadc $0,%r9",
                0x40,
            ),
            (
                "mov $32,%ecx\nbt %ecx,%eax\nsbb %r8,%r9\nbtr %rcx,%rax\nbsr %rax,%rax",
                0x40,
            ),
            // partial_reg_8_16 (Config::narrow_fast): 8/16-bit and AH..BH
            // forms with their flags dead, then live
            (
                "cmp %r8,%r9\nor $5,%al\nand $0xf0,%ah\nxor $0x1234,%cx\nadd $3,%bh\nsub $1,%ch\nadd $0xff,%dh\ncmp %r10,%r11",
                0x8d5,
            ),
            (
                "add %ah,%al\nsub %bh,%cl\nand %al,%dh\nor %bh,%ch\nadd %ah,%ah\nxor %ch,%bl\ncmp %r8,%r9",
                0x8d5,
            ),
            (
                "incb %al\ndecb %bh\nincw %cx\nnegb %dl\nnegw %bx\nnotb %ah\nnotw %cx\ncmp %r8,%r9",
                0x8d5,
            ),
            (
                "mov %ah,%cl\nmov %al,%al\nmov %bh,%bh\nmovb $0,%dh\nmovw $0,%bx\nmovsbw %ah,%dx\nmovsbw %cl,%ax\nadd %r8,%r9",
                0x8d5,
            ),
            (
                "add %ah,%al\nsetc %r8b\nor $5,%ah\njz 1f\ninc %r9\n1:\nincb %ch",
                0x8d5,
            ),
        ]
        .iter()
        .enumerate()
        {
            let obj = testkit::assemble(&format!("_p:\n{body}\n_e:\n")).expect("assemble");
            let code = obj.func("p");
            for seed in 0..8u64 {
                let mut rng = Rng(0xe4c1_0000 ^ (n as u64) << 8 ^ seed);
                let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
                let snap = testkit::random_snap(&mut rng, data.len() as u64);
                let case = Case {
                    name: body,
                    code,
                    data: &data,
                    snap,
                    flag_mask: flags,
                };
                let want = testkit::run_emulated(&case, Mode::Interp, Default::default());
                for (arm, c) in [("engine", engine), ("killed", killed)] {
                    let got = testkit::run_emulated(&case, Mode::Jit, c);
                    let d = match (&want, &got) {
                        (Ok(w), Ok(g)) => testkit::diff(w, g, flags),
                        (Err(w), Err(g)) if w == g => String::new(),
                        (w, g) => format!("{:?} / {:?}", w.as_ref().err(), g.as_ref().err()),
                    };
                    if !d.is_empty() {
                        failures.push(format!("{body} seed {seed} {arm}:\n{d}"));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{}",
            failures[..failures.len().min(4)].join("\n")
        );
    }

    /// A panic in the emulator ends the process with status 134 and its message, not a
    /// SIGABRT that Wine would deliver to the guest (Wukong's self-deadlock). The test
    /// runs itself as a child that panics.
    #[test]
    fn a_panic_ends_the_process_with_134() {
        if std::env::var_os("XT_PANIC_CHILD").is_some() {
            super::exit_on_panic();
            panic!("xt test panic");
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::a_panic_ends_the_process_with_134",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("XT_PANIC_CHILD", "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code() == Some(134)
                && err.contains("xt test panic")
                && err.contains("vmmate-x86: panic: ending the process"),
            "status {:?}, stderr {err}",
            out.status
        );
    }

    /// VMMATE_X86_CALLINL: on for both x64 and i386 unless
    /// exactly 0; VMMATE_X86_CALLINL_MAX clamped to 1..=48, 24 when unset or not a number;
    /// VMMATE_X86_CALLINL_BIG at most 136 (0 off), 136 on x64 and 0 on i386 when unset or not a
    /// number; VMMATE_X86_CALLINL_TAIL on for x64 and off for i386.
    #[test]
    fn callinl_is_on_unless_0_and_its_caps_are_clamped() {
        use vmmate_x86::jit::{CALL_INLINE_BIG, CALL_INLINE_DEFAULT, CALL_INLINE_MAX};
        let src: String = include_str!("lib.rs").split_whitespace().collect();
        assert!(src.contains(&format!(
            r#"call_inline:on_unless_0("{}"),"#,
            "VMMATE_X86_CALLINL"
        )));
        assert!(src.contains(&format!(
            r#"call_inline_big:call_inline_big(std::env::var("{}").ok().as_deref(),0,),"#,
            "VMMATE_X86_CALLINL_BIG"
        )));
        assert!(src.contains(&format!(
            r#"cfg.call_inline_big=call_inline_big(std::env::var("{}").ok().as_deref(),vmmate_x86::jit::CALL_INLINE_BIG,);"#,
            "VMMATE_X86_CALLINL_BIG"
        )));
        if std::env::var_os("VMMATE_X86_CALLINL").is_none() {
            assert!(super::x64_config().call_inline, "unset: on for x64");
            assert!(super::config_from_env().call_inline, "unset: on for i386");
            assert!(
                super::i386_config().call_inline,
                "unset: on for i386_config"
            );
        }
        if std::env::var_os("VMMATE_X86_CALLINL_BIG").is_none() {
            assert_eq!(super::x64_config().call_inline_big, CALL_INLINE_BIG);
            assert_eq!(super::config_from_env().call_inline_big, 0);
            assert_eq!(super::i386_config().call_inline_big, 0);
        }
        if std::env::var_os("VMMATE_X86_CALLINL_TAIL").is_none() {
            assert!(super::x64_config().call_inline_tail);
            assert!(!super::config_from_env().call_inline_tail);
            assert!(!super::i386_config().call_inline_tail);
        }
        assert_eq!(
            super::call_inline_big(None, CALL_INLINE_BIG),
            CALL_INLINE_BIG
        );
        assert_eq!(
            super::call_inline_big(Some("x"), CALL_INLINE_BIG),
            CALL_INLINE_BIG
        );
        assert_eq!(super::call_inline_big(Some("0"), CALL_INLINE_BIG), 0);
        assert_eq!(super::call_inline_big(Some(" 40 "), CALL_INLINE_BIG), 40);
        assert_eq!(
            super::call_inline_big(Some("999"), CALL_INLINE_BIG),
            CALL_INLINE_BIG
        );
        assert_eq!(super::call_inline_big(None, 0), 0);
        assert_eq!(super::call_inline_big(Some("x"), 0), 0);
        assert_eq!(super::call_inline_big(Some("0"), 0), 0);
        assert_eq!(super::call_inline_big(Some(" 40 "), 0), 40);
        assert_eq!(super::call_inline_big(Some("999"), 0), CALL_INLINE_BIG);
        assert_eq!(CALL_INLINE_BIG, 136);
        assert_eq!(super::call_inline_max(None), CALL_INLINE_DEFAULT);
        assert_eq!(super::call_inline_max(Some("x")), CALL_INLINE_DEFAULT);
        assert_eq!(super::call_inline_max(Some("0")), 1);
        assert_eq!(super::call_inline_max(Some(" 12 ")), 12);
        assert_eq!(super::call_inline_max(Some("999")), CALL_INLINE_MAX);
        assert_eq!(CALL_INLINE_MAX, 48);
    }

    /// HOT-TIER stage B: on in the engine unless exactly 0.
    #[test]
    fn t2func_switches_are_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"tier2_func: on_unless_0("VMMATE_X86_T2FUNC")"#));
        assert!(src.contains(r#"t2func_callout: on_unless_0("VMMATE_X86_T2FUNC_CALLOUT")"#));
        assert!(src.contains(
            r#"t2func_icall: std::env::var("VMMATE_X86_T2FUNC_ICALL").as_deref() == Ok("1")"#
        ));
        assert!(src.contains(
            r#"t2func_ret: std::env::var("VMMATE_X86_T2FUNC_RET").as_deref() == Ok("1")"#
        ));
        let c = config_from_env();
        if std::env::var_os("VMMATE_X86_T2FUNC_ICALL").is_none() {
            assert!(!c.t2func_icall, "unset: off");
        }
        if std::env::var_os("VMMATE_X86_T2FUNC_RET").is_none() {
            assert!(!c.t2func_ret, "unset: off");
        }
        if std::env::var_os("VMMATE_X86_T2FUNC").is_none() {
            assert!(c.tier2_func, "unset: on");
        }
        if std::env::var_os("VMMATE_X86_T2FUNC_HOT").is_none() {
            assert_eq!(c.t2func_hot, vmmate_x86::jit::T2FUNC_HOT_DEFAULT);
        }
        if std::env::var_os("VMMATE_X86_T2FUNC_K").is_none() {
            assert_eq!(c.t2func_k, vmmate_x86::jit::T2FUNC_K_DEFAULT);
        }
    }

    /// VMMATE_X86_T2FUNC_HOT and _K: numbers inside their ranges only.
    #[test]
    fn t2func_numbers_parse_inside_their_ranges() {
        assert_eq!(parse_in(None, 1..=4), None);
        assert_eq!(parse_in(Some("3"), 1..=4), Some(3));
        assert_eq!(parse_in(Some("3"), 4..=8), None);
        assert_eq!(parse_in(Some("0"), 1..=256), None);
        assert_eq!(parse_in(Some("x"), 1..=4), None);
        assert_eq!(parse_in(Some("4096"), 1..=1 << 30), Some(4096));
    }

    /// CALLINL-U and CALLINL-X87: on in the engine unless exactly 0, each on its own
    /// (whatever VMMATE_X86_CALLINL says).
    #[test]
    fn callinl_unit_and_x87_are_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"call_inline_unit: on_unless_0("VMMATE_X86_CALLINL_UNIT")"#));
        assert!(src.contains(r#"call_inline_x87: on_unless_0("VMMATE_X86_CALLINL_X87")"#));
        let c = config_from_env();
        if std::env::var_os("VMMATE_X86_CALLINL_UNIT").is_none() {
            assert!(c.call_inline_unit, "unset: on");
        }
        if std::env::var_os("VMMATE_X86_CALLINL_X87").is_none() {
            assert!(c.call_inline_x87, "unset: on");
        }
        if std::env::var_os("VMMATE_X86_CALLINL").is_none() {
            assert!(c.call_inline, "CALLINL on for i386");
        }
    }

    /// VMMATE_X86_REGION (docs/release/all-on-switches.md): tier-1 regions at cap 256 when
    /// unset, `0` the kill switch, `1,<n>` the cap.
    #[test]
    fn region_is_on_unless_exactly_0() {
        use vmmate_x86::jit::{REGION_DEFAULT, region_switch};
        let src: String = include_str!("lib.rs").split_whitespace().collect();
        // (the name formatted in: this test's own text never matches)
        assert!(src.contains(&format!(
            r#"region_switch(Some(std::env::var("{}").as_deref().unwrap_or("1"),"#,
            "VMMATE_X86_REGION"
        )));
        assert_eq!(region_switch(Some("1")), REGION_DEFAULT);
        assert_eq!(region_switch(Some("0")), 0);
        assert_eq!(region_switch(Some("1,64")), 64);
    }

    /// The XPERF flips: blocks on given-up code pages check their bytes at entry
    /// unless VMMATE_X86_GIVENUP_CHECK is exactly 0; `all` still checks every block.
    #[test]
    fn given_up_checks_are_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"given_up_checks: on_unless_0("VMMATE_X86_GIVENUP_CHECK")"#));
        assert!(src.contains(
            r#"check_every_block: std::env::var("VMMATE_X86_GIVENUP_CHECK").as_deref() == Ok("all")"#
        ));
        if std::env::var_os("VMMATE_X86_GIVENUP_CHECK").is_none() {
            let c = super::config_from_env();
            assert!(c.given_up_checks, "unset: on");
            assert!(!c.check_every_block, "unset: given-up pages only");
        }
    }

    /// XPERF-JITAPP (the XPERF flips): parked blocks revived in the engine unless
    /// VMMATE_X86_JITAPP is exactly 0 (off unless exactly 1 before), x64 and i386 alike.
    #[test]
    fn jitapp_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"jitapp: on_unless_0("VMMATE_X86_JITAPP")"#));
        if std::env::var_os("VMMATE_X86_JITAPP").is_none() {
            assert!(super::config_from_env().jitapp, "unset: on");
        }
    }

    /// The all-on build's levers (docs/release/all-on-switches.md): each read through
    /// `on_unless_0`, so unset is on and `0` the kill switch.
    #[test]
    fn all_on_levers_are_on_unless_exactly_0() {
        assert!(super::on_value(None));
        assert!(super::on_value(Some("1")));
        assert!(!super::on_value(Some("0")));
        let src = include_str!("lib.rs");
        for name in [
            "VMMATE_X86_X87_CARRY",
            "VMMATE_X86_X87_PE_STICKY",
            "VMMATE_X86_X87_VCACHE",
            "VMMATE_X86_X87_SCREEN_RUN",
            "VMMATE_X86_FLAGS_CALLS",
            "VMMATE_X86_CALL_NEXT",
            "VMMATE_X86_CF_INCDEC",
            "VMMATE_X86_YCACHE_LOOP",
            "VMMATE_X86_NZCV_JCC",
            "VMMATE_X86_X87_ZONE_LINKS",
            "VMMATE_X86_NATIVE_FORMS",
            "VMMATE_X86_ZEROIDIOM",
            "VMMATE_X86_LOOPSTEADY",
            "VMMATE_X86_STAGE_JIT",
            "VMMATE_X86_PRELOCK",
            "VMMATE_X86_SMC_TRIM",
            "VMMATE_X86_PARK_RANGE",
            "VMMATE_X86_FALLSB_BACK",
            "VMMATE_X86_FALLSB_F2",
            "VMMATE_X86_FALLSB_CHURN",
            "VMMATE_X86_IND_PROBE",
            "VMMATE_X86_NATIVE_FPCR",
            "VMMATE_X86_EC_RET_SLOT",
            "VMMATE_X86_CALL_CONT",
            "VMMATE_X86_FAULT_FLAGS",
            "VMMATE_X86_SPLIT_LOCK_EXACT",
            "VMMATE_X86_SPINWAIT",
        ] {
            assert!(
                src.contains(&format!("on_unless_0(\"{name}\")")),
                "{name} reads through on_unless_0"
            );
        }
        assert!(
            src.contains(r#"fallsb: std::env::var("VMMATE_X86_FALLSB").as_deref() == Ok("1")"#),
            "FALLSB ships default off, =1 turns it on"
        );
        assert!(
            src.contains(
                r#"split_asym: std::env::var("VMMATE_X86_SPLIT_ASYM").as_deref() == Ok("1")"#
            ),
            "X86_SPLIT_ASYM ships default off, =1 turns it on"
        );
        use vmmate_x86::fpx::Switch;
        assert_eq!(Switch::from_env(None), Switch::On);
        assert_eq!(Switch::from_env(Some("0")), Switch::Off);
        assert_eq!(Switch::from_env(Some("interp")), Switch::Interp);
        assert_eq!(Switch::from_env(Some("1")), Switch::On);
        assert_eq!(Switch::from_env(Some("yes")), Switch::On);
    }

    use super::*;

    /// The XPERF flips (docs/release/all-on-switches.md): each on in the engine unless
    /// its variable is exactly `0` (X87_F64 is off again, below).
    #[test]
    fn xperf_flips_are_on_unless_exactly_0() {
        use vmmate_x86::jit::{AVXQ_ALL, avxq_from};
        assert_eq!(avxq_from(None), AVXQ_ALL, "AVXQ unset: every lever");
        assert_eq!(avxq_from(Some("1")), AVXQ_ALL);
        assert_eq!(avxq_from(Some("0")), 0, "AVXQ=0: none");
        if std::env::var_os("VMMATE_X86_AVXQ").is_none() {
            assert_eq!(config_from_env().avxq, AVXQ_ALL, "AVXQ unset: on");
        }
    }

    /// X87_F64, X87_RANGE and MMXLAZY are on unless exactly `0` (with X87_RANGE the
    /// double runs no longer cost Heaven; docs/release/all-on-switches.md, READY).
    #[test]
    fn x87_f64_range_and_mmxlazy_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        for (field, name) in [
            ("x87_f64", "VMMATE_X86_X87_F64"),
            ("x87_range", "VMMATE_X86_X87_RANGE"),
            ("mmx_lazy", "VMMATE_X86_MMXLAZY"),
        ] {
            assert!(
                src.contains(&format!("{field}: on_unless_0(\"{name}\")")),
                "{name} reads as on unless =0"
            );
        }
        let c = config_from_env();
        for (on, name) in [
            (c.x87_f64, "VMMATE_X86_X87_F64"),
            (c.x87_range, "VMMATE_X86_X87_RANGE"),
            (c.mmx_lazy, "VMMATE_X86_MMXLAZY"),
        ] {
            if std::env::var_os(name).is_none() {
                assert!(on, "{name} unset: on");
            }
        }
    }

    /// OPT-X64: MMXV, MMXWB, MMXWARM, MMXR and MMXLOOP are on unless exactly `0`
    /// (with MMXLAZY above; ship-all-ON, CREW rule of 27 Nov).
    #[test]
    fn mmx_pool_switches_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        let c = config_from_env();
        for (field, name, on) in [
            ("mmxv", "VMMATE_X86_MMXV", c.mmxv),
            ("mmxwb", "VMMATE_X86_MMXWB", c.mmxwb),
            ("mmx_warm", "VMMATE_X86_MMXWARM", c.mmx_warm),
            ("mmxr", "VMMATE_X86_MMXR", c.mmxr),
            ("mmx_loop", "VMMATE_X86_MMXLOOP", c.mmx_loop),
        ] {
            assert!(
                src.contains(&format!("{field}: on_unless_0(\"{name}\")")),
                "{name} reads as on unless =0"
            );
            if std::env::var_os(name).is_none() {
                assert!(on, "{name} unset: on");
            }
        }
    }

    /// OPT-X64 S1 VRA: on unless VMMATE_X86_VRA is exactly `0` (x64 and i386).
    #[test]
    fn vra_switch_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(
            src.contains("vra: on_unless_0(\"VMMATE_X86_VRA\")"),
            "VMMATE_X86_VRA reads as on unless =0"
        );
        if std::env::var_os("VMMATE_X86_VRA").is_none() {
            assert!(config_from_env().vra, "VMMATE_X86_VRA unset: on");
            assert!(super::x64_config().vra, "VMMATE_X86_VRA unset: on for x64");
            assert!(
                super::i386_config().vra,
                "VMMATE_X86_VRA unset: on for i386"
            );
        }
    }

    /// X87-STATIC: =2 unless VMMATE_X86_X87_STATIC is exactly 0 (off) or 1 (step 1).
    #[test]
    fn x87_static_is_2_unless_0_or_1() {
        assert_eq!(x87_static_from(None), (true, true), "unset: =2");
        assert_eq!(x87_static_from(Some("2")), (true, true));
        assert_eq!(x87_static_from(Some("1")), (true, false));
        assert_eq!(x87_static_from(Some("0")), (false, false), "=0: off");
        if std::env::var_os("VMMATE_X86_X87_STATIC").is_none() {
            let c = config_from_env();
            assert!(c.x87_static && c.x87_static_arith, "unset: on");
        }
    }

    /// XPERF-ADDR32FOLD: on unless VMMATE_X86_ADDR32FOLD is exactly 0 (the
    /// guard at 4 GB still decides, vmmate_x86::jit::addr32_guard).
    #[test]
    fn addr32_fold_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"addr32_fold: on_unless_0("VMMATE_X86_ADDR32FOLD"),"#));
        if std::env::var_os("VMMATE_X86_ADDR32FOLD").is_none() {
            assert!(config_from_env().addr32_fold, "unset: on");
        }
    }

    /// RDTSC_PLAIN: on unless VMMATE_X86_RDTSC_PLAIN is exactly 0, and only with
    /// FENCE_LITE.
    #[test]
    fn rdtsc_plain_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"rdtsc_plain: on_unless_0("VMMATE_X86_RDTSC_PLAIN")"#));
        if std::env::var_os("VMMATE_X86_RDTSC_PLAIN").is_none()
            && std::env::var_os("VMMATE_X86_FENCE_LITE").is_none()
        {
            assert!(config_from_env().rdtsc_plain, "unset: on");
        }
    }

    /// ADDR32CARRY: on unless VMMATE_X86_ADDR32CARRY is exactly 0.
    #[test]
    fn addr32_carry_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"addr32_carry: on_unless_0("VMMATE_X86_ADDR32CARRY"),"#));
        if std::env::var_os("VMMATE_X86_ADDR32CARRY").is_none() {
            assert!(config_from_env().addr32_carry, "unset: on");
        }
    }

    /// X87-PEROP: short x87 runs are on unless VMMATE_X86_X87_SHORT is exactly 0.
    #[test]
    fn x87_short_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_short: on_unless_0("VMMATE_X86_X87_SHORT"),"#));
        if std::env::var_os("VMMATE_X86_X87_SHORT").is_none() {
            assert!(config_from_env().x87_short, "unset: on");
        }
    }

    /// X87-G1: x87 runs across integer instructions are on unless VMMATE_X86_X87_G1 is
    /// exactly 0.
    #[test]
    fn x87_g1_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_g1: on_unless_0("VMMATE_X86_X87_G1"),"#));
        if std::env::var_os("VMMATE_X86_X87_G1").is_none() {
            assert!(config_from_env().x87_g1, "unset: on");
        }
    }

    /// X87-NEON part A: FNSTSW and side-exit Jccs inside x87 runs are on unless
    /// VMMATE_X86_X87_NEON is exactly 0.
    #[test]
    fn x87_neon_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_neon: on_unless_0("VMMATE_X86_X87_NEON"),"#));
        if std::env::var_os("VMMATE_X86_X87_NEON").is_none() {
            assert!(config_from_env().x87_neon, "unset: on");
        }
    }

    /// X87-NEON part E: certified x87 runs without the FPCR zone are on unless
    /// VMMATE_X86_X87_NEON_ZONE is exactly 0.
    #[test]
    fn x87_neon_zone_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_neon_zone: on_unless_0("VMMATE_X86_X87_NEON_ZONE"),"#));
        if std::env::var_os("VMMATE_X86_X87_NEON_ZONE").is_none() {
            assert!(config_from_env().x87_neon_zone, "unset: on");
        }
    }

    /// X87-NEON part D1: FCOMI/FUCOMI(P) flags in NZCV and as run forms are on unless
    /// VMMATE_X86_X87_NEON_FCOMI is exactly 0.
    #[test]
    fn x87_neon_fcomi_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_neon_fcomi: on_unless_0("VMMATE_X86_X87_NEON_FCOMI"),"#));
        if std::env::var_os("VMMATE_X86_X87_NEON_FCOMI").is_none() {
            assert!(config_from_env().x87_neon_fcomi, "unset: on");
        }
    }

    /// x87 moves outside runs without the FPCR zone are on unless
    /// VMMATE_X86_X87_FPCRFREE is exactly 0.
    #[test]
    fn x87_fpcr_free_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_fpcr_free: on_unless_0("VMMATE_X86_X87_FPCRFREE"),"#));
        if std::env::var_os("VMMATE_X86_X87_FPCRFREE").is_none() {
            assert!(config_from_env().x87_fpcr_free, "unset: on");
        }
    }

    /// The x87 result-window test is on unless VMMATE_X86_X87_WINDOW is
    /// exactly 0.
    #[test]
    fn x87_window_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"x87_window: on_unless_0("VMMATE_X86_X87_WINDOW"),"#));
        if std::env::var_os("VMMATE_X86_X87_WINDOW").is_none() {
            assert!(config_from_env().x87_window, "unset: on");
        }
    }

    /// NAN-HW: both processes (x64 and the WoW64 one) apply VMMATE_X86_NAN_HW right
    /// after their TSO decision and the FP host probe (Config::afp, which nan_hw reads), on
    /// unless exactly 0.
    #[test]
    fn nan_hw_is_on_unless_exactly_0_in_both_processes() {
        fn after_probe(src: &str, from: usize, call: &str, what: &str) {
            let tso = from + src[from..].find("cfg.tso = Tso::Rcpc;").expect(what);
            let probe = tso + src[tso..].find("probe_fp_host();").expect(what);
            assert!(
                probe - tso < 400,
                "{what}: FP host probe right after the TSO decision"
            );
            let afp = probe + src[probe..].find("cfg.afp = false;").expect(what);
            assert!(afp - probe < 200, "{what}: probe clears Config::afp");
            assert!(
                src[afp..afp + 100].contains(call),
                "{what}: right after the probe"
            );
        }
        let lib = include_str!("lib.rs");
        let at = lib.find("fn process_jit()").expect("process_jit");
        after_probe(lib, at, "nan_hw_env(&mut cfg);", "x64");
        after_probe(
            include_str!("wow.rs"),
            0,
            "crate::nan_hw_env(&mut cfg);",
            "i386",
        );
        assert!(on_value(None), "unset: on");
        assert!(!on_value(Some("0")));
    }

    /// NAN-HW: the exact-NaN checks go only under hardware TSO (every thread in the x86-64
    /// compatibility mode) without Config::afp (the mode under FPCR.AH = 1 is unprobed), for
    /// x64 and i386 configurations alike, and stay with =0.
    #[test]
    fn nan_hw_clears_exact_nan_only_under_hardware_tso() {
        for bits32 in [false, true] {
            for tso in [Tso::Hardware, Tso::Rcpc, Tso::None, Tso::AcqRel, Tso::Fence] {
                for (on, afp) in [(true, false), (false, false), (true, true), (false, true)] {
                    let mut cfg = Config {
                        bits32,
                        tso,
                        afp,
                        exact_nan: true,
                        ..Config::default()
                    };
                    nan_hw(&mut cfg, on);
                    assert_eq!(
                        cfg.exact_nan,
                        !(on && tso == Tso::Hardware && !afp),
                        "bits32 {bits32} {tso:?} on {on} afp {afp}"
                    );
                }
            }
            let mut cfg = Config {
                bits32,
                tso: Tso::Hardware,
                exact_nan: false,
                ..Config::default()
            };
            nan_hw(&mut cfg, false);
            assert!(!cfg.exact_nan, "VMMATE_X86_EXACT_NAN=0 stays off");
        }
    }

    /// TIER2-EC: tier 2 is on unless VMMATE_X86_TIER2 is exactly 0, at 32
    /// profiled iterations (it was previously off unless exactly 1).
    #[test]
    fn tier2_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"tier2: if on_unless_0("VMMATE_X86_TIER2") {"#));
        if std::env::var_os("VMMATE_X86_TIER2").is_none()
            && std::env::var_os("VMMATE_X86_TIER2_ITERS").is_none()
        {
            assert_eq!(config_from_env().tier2, 32, "unset: on, 32 iterations");
        }
    }

    /// x64 units are off by default (`unit64_cap`, `x64_config`): only `VMMATE_X86_UNIT=1` (or
    /// `=1,<n>`) or `VMMATE_X86_FUNC=1` turns them on, while i386 keeps them on.
    /// `VMMATE_X86_UNIT_FLAGS2` is on unless `=0`, `VMMATE_X86_UNIT_HEAT` defaults to
    /// `UNIT_HEAT_DEFAULT` (16, `=0` immediate), and hot-entry units stop at loop heads tier 2
    /// holds unless `VMMATE_X86_UNIT_T2STOP` is `0`.
    #[test]
    fn x64_units_only_when_asked() {
        use vmmate_x86::jit::{UNIT_CAP_DEFAULT, UNIT_HEAT_DEFAULT};
        let cap = |env: &[(&str, &str)]| {
            let get = |n: &str| {
                env.iter()
                    .find(|(k, _)| n.strip_prefix("VMMATE_X86_") == Some(*k))
                    .map(|(_, v)| v.to_string())
            };
            super::unit64_cap(func_switches(get).unit_cap, get)
        };
        let d = UNIT_CAP_DEFAULT;
        assert_eq!(cap(&[]), 0);
        assert_eq!(cap(&[("STATEMAP", "1")]), 0);
        assert_eq!(cap(&[("FUNC", "2")]), 0);
        assert_eq!(cap(&[("FUNC", "1")]), d);
        assert_eq!(cap(&[("UNIT", "1")]), d);
        assert_eq!(cap(&[("UNIT", "1,64")]), 64);
        assert_eq!(cap(&[("UNIT", "0")]), 0);
        assert_eq!(cap(&[("FUNC", "0")]), 0);
        assert_eq!(cap(&[("FUNC", "0"), ("UNIT", "1")]), 0);
        assert_eq!(cap(&[("FUNC", "1"), ("UNIT", "0")]), 0);
        assert_eq!(super::unit_heat_from(None), UNIT_HEAT_DEFAULT);
        assert_eq!(super::unit_heat_from(Some("0")), 0);
        assert_eq!(super::unit_heat_from(Some(" 0 ")), 0);
        assert_eq!(super::unit_heat_from(Some("32")), 32);
        assert_eq!(super::unit_heat_from(Some(" 32 ")), 32);
        assert_eq!(super::unit_heat_from(Some("99999")), UNIT_HEAT_DEFAULT);
        assert_eq!(super::unit_heat_from(Some("x")), UNIT_HEAT_DEFAULT);
        if std::env::var_os("VMMATE_X86_UNIT").is_none()
            && std::env::var_os("VMMATE_X86_FUNC").is_none()
            && std::env::var_os("VMMATE_X86_UNIT_FLAGS2").is_none()
            && std::env::var_os("VMMATE_X86_UNIT_HEAT").is_none()
        {
            let c = x64_config();
            assert_eq!(c.unit_cap, 0, "x64 unset: unit_cap off");
            assert!(c.unit_flags2, "x64 unset: unit_flags2 on");
            assert_eq!(c.unit_heat, UNIT_HEAT_DEFAULT, "x64 unset: unit_heat 16");
            let c32 = i386_config();
            assert_eq!(c32.unit_cap, d, "i386 unset: unit_cap on");
            assert!(!c32.unit_flags2, "i386 unset: unit_flags2 off");
            assert_eq!(c32.unit_heat, 0, "i386 unset: unit_heat 0");
        }
        let src = include_str!("lib.rs");
        assert!(src.contains(
            r#"j.set_unit_t2_stop(std::env::var("VMMATE_X86_UNIT_T2STOP").as_deref() != Ok("0"));"#
        ));
    }

    /// The unfair translation lock is off (std's mutex) unless VMMATE_X86_UNFAIR=1, with 128
    /// spins; VMMATE_X86_LOCK_SPIN tunes the spins (0 or garbage: 128).
    #[test]
    fn unfair_lock_only_with_its_switch() {
        let spin = |env: &[(&str, &str)]| {
            super::lock_spin(|n| {
                env.iter()
                    .find(|(k, _)| n.strip_prefix("VMMATE_X86_") == Some(*k))
                    .map(|(_, v)| v.to_string())
            })
        };
        assert_eq!(spin(&[]), 0);
        assert_eq!(spin(&[("UNFAIR", "0")]), 0);
        assert_eq!(spin(&[("UNFAIR", "2")]), 0);
        assert_eq!(spin(&[("LOCK_SPIN", "16")]), 0);
        assert_eq!(spin(&[("UNFAIR", "1")]), 128);
        assert_eq!(spin(&[("UNFAIR", "1"), ("LOCK_SPIN", "16")]), 16);
        assert_eq!(spin(&[("UNFAIR", "1"), ("LOCK_SPIN", "0")]), 128);
        assert_eq!(spin(&[("UNFAIR", "1"), ("LOCK_SPIN", "x")]), 128);
        assert_eq!(spin(&[("UNFAIR", "0"), ("LOCK_SPIN", "16")]), 0);
    }

    /// TIER3 (docs/designs/x86-tier3.md): VMMATE_X86_FUNC's precedence over STATEMAP, FLAGS2,
    /// YWB and UNIT as config_from_env reads them, and the engine default (all four on, UNIT at its
    /// default cap).
    #[test]
    fn tier3_switch_precedence() {
        use vmmate_x86::jit::{FuncSwitches, UNIT_CAP_DEFAULT, UNIT_CAP_MAX};
        type Env<'a> = &'a [(&'a str, &'a str)];
        let read = |env: Env| {
            super::func_switches(|n| {
                env.iter()
                    .find(|(k, _)| n.strip_prefix("VMMATE_X86_") == Some(*k))
                    .map(|(_, v)| v.to_string())
            })
        };
        let off = FuncSwitches::default();
        // (UNIT on unless it says 0: WP-E's default; without STATEMAP it is all that stays)
        let unit = FuncSwitches {
            unit_cap: UNIT_CAP_DEFAULT,
            ..off
        };
        // (FLAGS2 and YWB on with STATEMAP unless they say 0: WP-B's and WP-C's defaults)
        let all = FuncSwitches {
            statemap: true,
            flags2: true,
            ywb: true,
            unit_cap: UNIT_CAP_DEFAULT,
        };
        let no_unit = FuncSwitches { unit_cap: 0, ..all };
        let no_f2 = FuncSwitches {
            flags2: false,
            ..all
        };
        let no_ywb = FuncSwitches { ywb: false, ..all };
        let cases: &[(Env, FuncSwitches)] = &[
            (&[], all),
            (&[("FLAGS2", "0")], no_f2),
            (&[("YWB", "0")], no_ywb),
            (&[("UNIT", "0")], no_unit),
            // set to anything but 1 or 1,<n> (empty too): off, as before the default
            (&[("UNIT", "")], no_unit),
            (&[("STATEMAP", "0")], unit),
            (&[("FUNC", "0")], off),
            (
                &[
                    ("STATEMAP", "0"),
                    ("FLAGS2", "0"),
                    ("YWB", "0"),
                    ("UNIT", "0"),
                ],
                off,
            ),
            (&[("STATEMAP", "1")], all),
            (&[("STATEMAP", "1"), ("FLAGS2", "1")], all),
            (&[("STATEMAP", "1"), ("FLAGS2", "0")], no_f2),
            (&[("STATEMAP", "1"), ("YWB", "1")], all),
            (&[("STATEMAP", "1"), ("YWB", "0")], no_ywb),
            // FLAGS2 and YWB only with STATEMAP, which is on unless it says 0
            (&[("FLAGS2", "1"), ("YWB", "1")], all),
            (&[("STATEMAP", "0"), ("FLAGS2", "1"), ("YWB", "1")], unit),
            (&[("STATEMAP", "2"), ("FLAGS2", "1")], unit),
            (&[("UNIT", "1")], all),
            (
                &[("UNIT", "1,64")],
                FuncSwitches {
                    unit_cap: 64,
                    ..all
                },
            ),
            (
                &[("UNIT", "1,4")],
                FuncSwitches {
                    unit_cap: 16,
                    ..all
                },
            ),
            (
                &[("UNIT", "1,99999")],
                FuncSwitches {
                    unit_cap: UNIT_CAP_MAX,
                    ..all
                },
            ),
            (&[("UNIT", "1,x")], no_unit),
            (&[("UNIT", "on")], no_unit),
            // the umbrella
            (&[("FUNC", "1")], all),
            (
                &[("FUNC", "1"), ("UNIT", "1,2048")],
                FuncSwitches {
                    unit_cap: 2048,
                    ..all
                },
            ),
            // each one's own 0 kills it under FUNC=1; without STATEMAP FLAGS2 and YWB go too
            (&[("FUNC", "1"), ("FLAGS2", "0")], no_f2),
            (&[("FUNC", "1"), ("YWB", "0")], no_ywb),
            (&[("FUNC", "1"), ("UNIT", "0")], no_unit),
            (&[("FUNC", "1"), ("STATEMAP", "0")], unit),
            // FUNC=0 wins over everything
            (
                &[
                    ("FUNC", "0"),
                    ("STATEMAP", "1"),
                    ("FLAGS2", "1"),
                    ("YWB", "1"),
                    ("UNIT", "1,1024"),
                ],
                off,
            ),
            // any other FUNC value is unset
            (&[("FUNC", "yes"), ("STATEMAP", "1")], all),
        ];
        for &(env, want) in cases {
            assert_eq!(read(env), want, "{env:?}");
        }
        // config_from_env takes all four fields from func_switches over the environment
        let src = include_str!("lib.rs");
        assert!(src.contains("let func = func_switches(|n| std::env::var(n).ok());"));
        assert!(src.contains(
            "        statemap: func.statemap,
        flags2: func.flags2,
        ywb: func.ywb,
        unit_cap: func.unit_cap,
"
        ));
        let names = ["FUNC", "STATEMAP", "FLAGS2", "YWB", "UNIT"];
        if names
            .iter()
            .all(|k| std::env::var_os(format!("VMMATE_X86_{k}")).is_none())
        {
            let c = config_from_env();
            assert_eq!(
                (c.statemap, c.flags2, c.ywb, c.unit_cap),
                (true, true, true, UNIT_CAP_DEFAULT)
            );
        }
    }

    /// config_from_env's own TIER3 fields under a set environment: each case runs this test again
    /// in a child process of the test binary with the case's variables (the switches unset
    /// otherwise), which checks config_from_env there. STATEMAP=0 and FUNC=0 kill STATEMAP (as
    /// does any STATEMAP value but 1 without FUNC=1), and with it FLAGS2 and YWB; FLAGS2=0,
    /// YWB=0 and UNIT=0 kill only their own.
    #[test]
    fn tier3_switches_reach_config_from_env() {
        use vmmate_x86::jit::UNIT_CAP_DEFAULT;
        const WANT: &str = "VMMATE_XTAJIT_TEST_TIER3_WANT";
        let fields = |c: Config| format!("{:?}", (c.statemap, c.flags2, c.ywb, c.unit_cap));
        if let Ok(want) = std::env::var(WANT) {
            assert_eq!(fields(config_from_env()), want);
            return;
        }
        type Case<'a> = (&'a [(&'a str, &'a str)], (bool, bool, bool, u32));
        let cases: &[Case] = &[
            (&[], (true, true, true, UNIT_CAP_DEFAULT)),
            (
                &[("VMMATE_X86_STATEMAP", "0")],
                (false, false, false, UNIT_CAP_DEFAULT),
            ),
            (&[("VMMATE_X86_FUNC", "0")], (false, false, false, 0)),
            (
                &[("VMMATE_X86_STATEMAP", "off")],
                (false, false, false, UNIT_CAP_DEFAULT),
            ),
            (
                &[("VMMATE_X86_FLAGS2", "0")],
                (true, false, true, UNIT_CAP_DEFAULT),
            ),
            (
                &[("VMMATE_X86_YWB", "0")],
                (true, true, false, UNIT_CAP_DEFAULT),
            ),
            (&[("VMMATE_X86_UNIT", "0")], (true, true, true, 0)),
            (&[("VMMATE_X86_UNIT", "1,64")], (true, true, true, 64)),
            (
                &[("VMMATE_X86_FUNC", "1")],
                (true, true, true, UNIT_CAP_DEFAULT),
            ),
            (
                &[("VMMATE_X86_FLAGS2", "1"), ("VMMATE_X86_UNIT", "1,64")],
                (true, true, true, 64),
            ),
        ];
        let exe = std::env::current_exe().expect("the test binary");
        for &(env, want) in cases {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "tests::tier3_switches_reach_config_from_env",
                "--test-threads=1",
            ]);
            for k in ["FUNC", "STATEMAP", "FLAGS2", "YWB", "UNIT"] {
                cmd.env_remove(format!("VMMATE_X86_{k}"));
            }
            let want = format!("{want:?}");
            let out = cmd
                .envs(env.iter().copied())
                .env(WANT, &want)
                .output()
                .expect("the child");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{env:?}: want {want}\n{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// XPERF-T2I386: tier 2 for i386 guests is on unless VMMATE_X86_TIER2_I386 is exactly 0
    /// (the XPERF flips; off unless exactly 1 before).
    #[test]
    fn tier2_i386_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"tier2_i386: on_unless_0("VMMATE_X86_TIER2_I386")"#));
        if std::env::var_os("VMMATE_X86_TIER2_I386").is_none() {
            assert!(config_from_env().tier2_i386, "unset: on");
        }
    }

    /// The engine's MASKMOVDQU default (x86-emulator.md 10.55): on unless VMMATE_X86_MASKMOV is
    /// exactly 0, and config_from_env takes it from that rule.
    #[test]
    fn maskmov_is_on_in_the_engine_unless_zero() {
        use vmmate_x86::jit::{maskmov_from, maskmov_switch};
        assert!(maskmov_from(None));
        assert!(maskmov_from(Some("1")));
        assert!(!maskmov_from(Some("0")));
        for v in ["off", "false", "no", " 0", ""] {
            assert!(
                maskmov_from(Some(v)),
                "{v:?}: on (only 0 is the kill switch)"
            );
        }
        assert_eq!(config_from_env().maskmov_inline, maskmov_switch());
        if std::env::var_os("VMMATE_X86_MASKMOV").is_none() {
            assert!(config_from_env().maskmov_inline, "unset: on");
        }
    }

    /// XPERF-DISPATCH (the XPERF flips): cheaper block edges in the engine unless
    /// VMMATE_X86_DISPATCH2 is exactly 0 (off unless exactly 1 before), x64 and i386 alike.
    #[test]
    fn dispatch2_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"dispatch2: on_unless_0("VMMATE_X86_DISPATCH2")"#));
        assert!(on_value(Some("1")) && !on_value(Some("0")));
        if std::env::var_os("VMMATE_X86_DISPATCH2").is_none() {
            assert!(config_from_env().dispatch2, "unset: on");
        }
    }

    /// Valley joins (J2b `bcond_exact`, J2a `ret_hoist`, J1a `stub_mat`, J2d `leaf_poll`,
    /// J3b `ic_miss_trim`, J4 `ic_callinl`): on in the engine unless `=0`, x64 and i386 alike.
    #[test]
    fn joins_switches_are_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"bcond_exact: on_unless_0("VMMATE_X86_BCOND_EXACT")"#));
        assert!(src.contains(r#"ret_hoist: on_unless_0("VMMATE_X86_RET_HOIST")"#));
        assert!(src.contains(r#"stub_mat: on_unless_0("VMMATE_X86_STUB_MAT")"#));
        assert!(src.contains(r#"leaf_poll: on_unless_0("VMMATE_X86_LEAF_POLL")"#));
        assert!(src.contains(r#"ic_miss_trim: on_unless_0("VMMATE_X86_IC_MISS_TRIM")"#));
        assert!(src.contains(r#"ic_callinl: on_unless_0("VMMATE_X86_IC_CALLINL")"#));
        if std::env::var_os("VMMATE_X86_BCOND_EXACT").is_none() {
            assert!(config_from_env().bcond_exact, "bcond_exact unset: on");
            assert!(x64_config().bcond_exact, "x64 bcond_exact unset: on");
            assert!(i386_config().bcond_exact, "i386 bcond_exact unset: on");
        }
        if std::env::var_os("VMMATE_X86_RET_HOIST").is_none() {
            assert!(config_from_env().ret_hoist, "ret_hoist unset: on");
            assert!(x64_config().ret_hoist, "x64 ret_hoist unset: on");
            assert!(i386_config().ret_hoist, "i386 ret_hoist unset: on");
        }
        if std::env::var_os("VMMATE_X86_STUB_MAT").is_none() {
            assert!(config_from_env().stub_mat, "stub_mat unset: on");
            assert!(x64_config().stub_mat, "x64 stub_mat unset: on");
            assert!(i386_config().stub_mat, "i386 stub_mat unset: on");
        }
        if std::env::var_os("VMMATE_X86_LEAF_POLL").is_none() {
            assert!(config_from_env().leaf_poll, "leaf_poll unset: on");
            assert!(x64_config().leaf_poll, "x64 leaf_poll unset: on");
            assert!(i386_config().leaf_poll, "i386 leaf_poll unset: on");
        }
        if std::env::var_os("VMMATE_X86_IC_MISS_TRIM").is_none() {
            assert!(config_from_env().ic_miss_trim, "ic_miss_trim unset: on");
            assert!(x64_config().ic_miss_trim, "x64 ic_miss_trim unset: on");
            assert!(i386_config().ic_miss_trim, "i386 ic_miss_trim unset: on");
        }
        if std::env::var_os("VMMATE_X86_IC_CALLINL").is_none() {
            assert!(config_from_env().ic_callinl, "ic_callinl unset: on");
            assert!(x64_config().ic_callinl, "x64 ic_callinl unset: on");
            assert!(i386_config().ic_callinl, "i386 ic_callinl unset: on");
        }
    }

    /// `callinl:` process stats line appends IC inline sites, guard
    /// misses (`n/a` unless `VMMATE_X86_COUNT_IND=1`), and deopts without reordering the CALLINL
    /// prefix; `VMMATE_X86_IC_CALLINL_DEOPT` defaults to 64 and accepts `0` (off) or a count.
    /// Runs in a child process so sibling tests cannot mutate the process-wide counters between
    /// the reads and the stats lines.
    #[test]
    fn callinl_stats_line_reports_j4_counters() {
        const CHILD: &str = "XT_CALLINL_STATS_CHILD";
        const MARKER: &str = "CALLINL-STATS-CHILD checked";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "tests::callinl_stats_line_reports_j4_counters",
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
        let ic_sites = vmmate_x86::jit::IC_CALLINL_SITES.load(Ordering::Relaxed);
        let ic_misses = vmmate_x86::jit::IC_CALLINL_MISSES.load(Ordering::Relaxed);
        let ic_deopts = vmmate_x86::jit::IC_CALLINL_DEOPTS.load(Ordering::Relaxed);
        let ic_slots = vmmate_x86::jit::IC_CALLINL_DEOPT_SLOTS_USED.load(Ordering::Relaxed);
        let ic_cap = vmmate_x86::jit::IC_DEOPT_SLOTS;
        let ic_noslot = vmmate_x86::jit::IC_CALLINL_NOSLOT.load(Ordering::Relaxed);
        let plain = callinl_stats_line(false);
        let counted = callinl_stats_line(true);
        assert!(
            plain.starts_with("vmmate-x86: process: callinl: inlined sites "),
            "existing prefix preserved: {plain}"
        );
        let want_plain = format!(
            " ic inline sites {ic_sites} guard misses n/a deopts {ic_deopts} deopt slots {ic_slots}/{ic_cap} no slot {ic_noslot}"
        );
        let want_counted = format!(
            " ic inline sites {ic_sites} guard misses {ic_misses} deopts {ic_deopts} deopt slots {ic_slots}/{ic_cap} no slot {ic_noslot}"
        );
        assert!(
            plain.contains(&want_plain),
            "expected {want_plain:?} in {plain:?}"
        );
        assert!(
            counted.contains(&want_counted),
            "expected {want_counted:?} in {counted:?}"
        );
        assert!(
            plain
                .find("guard misses n/a (unit n/a)")
                .is_some_and(|i| plain.find(&want_plain).is_some_and(|j| j > i)),
            "J4 fields must be appended after existing CALLINL fields: {plain:?}"
        );

        assert_eq!(
            ic_callinl_deopt(None),
            vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT
        );
        assert_eq!(
            ic_callinl_deopt(Some("bad")),
            vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT
        );
        assert_eq!(ic_callinl_deopt(Some("0")), 0);
        assert_eq!(ic_callinl_deopt(Some(" 32 ")), 32);
        if std::env::var_os("VMMATE_X86_IC_CALLINL_DEOPT").is_none() {
            assert_eq!(
                config_from_env().ic_callinl_deopt,
                vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT
            );
            assert_eq!(
                x64_config().ic_callinl_deopt,
                vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT
            );
            assert_eq!(
                i386_config().ic_callinl_deopt,
                vmmate_x86::jit::IC_CALLINL_DEOPT_DEFAULT
            );
        }
        println!("{MARKER}");
    }

    /// SIMDLOWER: native SIMD lowerings in the engine unless
    /// VMMATE_X86_SIMDLOWER is exactly 0 (off unless exactly 1 before), x64 and i386 alike.
    #[test]
    fn simd_lower_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"simd_lower: on_unless_0("VMMATE_X86_SIMDLOWER")"#));
        if std::env::var_os("VMMATE_X86_SIMDLOWER").is_none() {
            assert!(config_from_env().simd_lower, "unset: on");
        }
    }

    /// XPERF-FLAGINL: on in the engine unless
    /// VMMATE_X86_FLAGINL is exactly 0 (off unless exactly 1 before).
    #[test]
    fn flag_inline_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"flag_inline: on_unless_0("VMMATE_X86_FLAGINL")"#));
        if std::env::var_os("VMMATE_X86_FLAGINL").is_none() {
            assert!(config_from_env().flag_inline, "unset: on");
        }
    }

    /// XLAT-2X SHUF1: single-source SHUFPS permutes in the
    /// engine unless VMMATE_X86_SHUF1 is exactly 0 (off unless exactly 1 before).
    #[test]
    fn shuf_single_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"shuf_single: on_unless_0("VMMATE_X86_SHUF1")"#));
        if std::env::var_os("VMMATE_X86_SHUF1").is_none() {
            assert!(config_from_env().shuf_single, "unset: on");
        }
    }

    /// XLAT-LINK (docs/designs/x86-xlink.md): T2POLL, T2RETFWD, CALLLIT
    /// and RINGFAULT in the engine unless each one's switch is exactly 0 (off unless exactly 1
    /// before).
    #[test]
    fn xlink_switches_are_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        for (field, name) in [
            ("t2_poll", "VMMATE_X86_T2POLL"),
            ("t2_ret_fwd", "VMMATE_X86_T2RETFWD"),
            ("call_lit", "VMMATE_X86_CALLLIT"),
            ("ring_fault", "VMMATE_X86_RINGFAULT"),
        ] {
            assert!(
                src.contains(&format!(r#"{field}: on_unless_0("{name}")"#)),
                "{name}"
            );
        }
        let c = config_from_env();
        for (on, name) in [
            (c.t2_poll, "VMMATE_X86_T2POLL"),
            (c.t2_ret_fwd, "VMMATE_X86_T2RETFWD"),
            (c.call_lit, "VMMATE_X86_CALLLIT"),
            (c.ring_fault, "VMMATE_X86_RINGFAULT"),
        ] {
            if std::env::var_os(name).is_none() {
                assert!(on, "{name} unset: on");
            }
        }
    }

    /// Locked operands without the granule test unless VMMATE_X86_LOCK_FAULTSPLIT
    /// is exactly 0.
    #[test]
    fn lock_faultsplit_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"lock_faultsplit: on_unless_0("VMMATE_X86_LOCK_FAULTSPLIT"),"#));
        if std::env::var_os("VMMATE_X86_LOCK_FAULTSPLIT").is_none() {
            assert!(config_from_env().lock_faultsplit, "unset: on");
        }
    }

    /// RING-KEEP: the return ring kept across runs unless
    /// VMMATE_X86_RING_KEEP is exactly 0.
    #[test]
    fn ring_keep_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"ring_keep: on_unless_0("VMMATE_X86_RING_KEEP"),"#));
        if std::env::var_os("VMMATE_X86_RING_KEEP").is_none() {
            assert!(config_from_env().ring_keep, "unset: on");
        }
    }

    /// FLAGX: wider FLAGS2 pending records in the engine unless VMMATE_X86_FLAGX is
    /// exactly 0.
    #[test]
    fn flagx_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"flagx: on_unless_0("VMMATE_X86_FLAGX")"#));
        if std::env::var_os("VMMATE_X86_FLAGX").is_none() {
            assert!(config_from_env().flagx, "unset: on");
        }
    }

    /// NZCV-CARRIER is off for x64 and on for i386 by default; setting VMMATE_X86_NZCV_CARRIER
    /// overrides both (=0 off, any other value such as =1 on).
    #[test]
    fn nzcv_carrier_is_off_for_x64_and_on_for_i386_by_default() {
        let lib = include_str!("lib.rs");
        let prod = &lib[..lib.find("#[cfg(test)]").expect("test mod")];
        assert!(prod.contains("nzcv_carrier: nzcv_carrier_env(false).0,"));
        assert!(
            include_str!("wow.rs").contains("cfg.nzcv_carrier = crate::nzcv_carrier_env(true).0;")
        );
        assert_eq!(nzcv_carrier_from(None, false), (false, "default x64"));
        assert_eq!(nzcv_carrier_from(None, true), (true, "default i386"));
        assert_eq!(nzcv_carrier_from(Some("0"), true), (false, "env"));
        assert_eq!(nzcv_carrier_from(Some("1"), false), (true, "env"));
        assert_eq!(nzcv_carrier_from(Some("0"), false), (false, "env"));
        if std::env::var_os("VMMATE_X86_NZCV_CARRIER").is_none() {
            assert!(!config_from_env().nzcv_carrier, "unset x64: off");
            // wow::i386_config() is skipped here because it calls enable_hw_tso() (per-thread
            // compat mode) and probe_fp_host() (global FZ_INERT/AFPCR atomics + temporary
            // process-wide SIGILL handler in vmmate_hostcaps::afpcr_works).
        }
    }

    /// CARRIER_REC is on unless VMMATE_X86_CARRIER_REC is exactly 0.
    #[test]
    fn carrier_rec_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"carrier_rec: on_unless_0("VMMATE_X86_CARRIER_REC")"#));
        if std::env::var_os("VMMATE_X86_CARRIER_REC").is_none() {
            assert!(config_from_env().carrier_rec, "unset: on");
        }
    }

    /// CARRIER_DYN_EXT is on unless VMMATE_X86_CARRIER_DYN_EXT is exactly 0.
    #[test]
    fn carrier_dyn_ext_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"carrier_dyn_ext: on_unless_0("VMMATE_X86_CARRIER_DYN_EXT")"#));
        if std::env::var_os("VMMATE_X86_CARRIER_DYN_EXT").is_none() {
            assert!(config_from_env().carrier_dyn_ext, "unset: on");
        }
    }

    /// CARRIER_EDGE_TRIM is on unless VMMATE_X86_CARRIER_EDGE_TRIM is exactly 0.
    #[test]
    fn carrier_edge_trim_is_on_unless_exactly_0() {
        let src = include_str!("lib.rs");
        assert!(src.contains(r#"carrier_edge_trim: on_unless_0("VMMATE_X86_CARRIER_EDGE_TRIM")"#));
        if std::env::var_os("VMMATE_X86_CARRIER_EDGE_TRIM").is_none() {
            assert!(config_from_env().carrier_edge_trim, "unset: on");
        }
    }

    /// OPT-OCTANE-FLAGS S-1: JCC_SINK and V8_CODEGEN are default on
    /// for x64 (`x64_config()` unless `=0`) and opt-in (`=1`) for i386 (`config_from_env()`).
    #[test]
    fn jcc_sink_and_v8_codegen_are_on_unless_exactly_0() {
        let lib = include_str!("lib.rs");
        let prod = &lib[..lib.find("#[cfg(test)]").expect("test mod")];
        assert!(prod.contains(r#"cfg.jcc_sink = on_unless_0("VMMATE_X86_JCC_SINK");"#));
        assert!(prod.contains(r#"cfg.v8_codegen = on_unless_0("VMMATE_X86_V8_CODEGEN");"#));
        assert!(
            prod.contains(
                r#"jcc_sink: std::env::var("VMMATE_X86_JCC_SINK").as_deref() == Ok("1"),"#
            )
        );
        assert!(prod.contains(
            r#"v8_codegen: std::env::var("VMMATE_X86_V8_CODEGEN").as_deref() == Ok("1"),"#
        ));
        if std::env::var_os("VMMATE_X86_JCC_SINK").is_none() {
            assert!(x64_config().jcc_sink, "unset x64: jcc_sink on");
            assert!(!config_from_env().jcc_sink, "unset i386/base: jcc_sink off");
        }
        if std::env::var_os("VMMATE_X86_V8_CODEGEN").is_none() {
            assert!(x64_config().v8_codegen, "unset x64: v8_codegen on");
            assert!(
                !config_from_env().v8_codegen,
                "unset i386/base: v8_codegen off"
            );
        }
    }

    /// DEFAULT-ON AUDIT: every translator switch the engine turns on by default is in
    /// the differential oracle's shipping set (vmmate-x86 tests/difforacle/allon.txt, read with
    /// the fields tests/difforacle/allon.rs sets beside it), so the oracle's allon tiers and the
    /// doa_* tests run what ships. Only the bool fields count, and only one on in the engine and
    /// off in the set: the set may run ahead of the engine (switches about to go on, lane levers
    /// this tree lacks are skipped).
    #[test]
    fn shipping_levers_are_all_in_the_oracle_set() {
        if std::env::vars().any(|(k, _)| k.starts_with("VMMATE_X86_")) {
            eprintln!("an x86 switch is set in the environment: the defaults are not what runs");
            return;
        }
        const LIST: &str = include_str!("../../vmmate-x86/tests/difforacle/allon.txt");
        let names: Vec<&str> = LIST
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter(|l| Config::default().with_levers(l).is_some())
            .collect();
        let mut set = Config::default()
            .with_levers(&names.join(","))
            .expect("allon.txt levers");
        // (allon.rs's fields without a lever)
        set.given_up_checks = true;
        set.vec_plain = true;
        set.inline_ec = true;
        set.ec_ret_slot = true;
        set.native_fpcr = true;
        fn fields(c: &Config) -> Vec<(String, String)> {
            let s = format!("{c:?}");
            let body = s
                .strip_prefix("Config { ")
                .and_then(|s| s.strip_suffix(" }"))
                .expect("Config's Debug form");
            let (mut out, mut depth, mut cur) = (Vec::new(), 0i32, String::new());
            for ch in body.chars() {
                match ch {
                    '{' | '(' | '[' => depth += 1,
                    '}' | ')' | ']' => depth -= 1,
                    ',' if depth == 0 => {
                        out.push(std::mem::take(&mut cur));
                        continue;
                    }
                    _ => {}
                }
                cur.push(ch);
            }
            out.push(cur);
            out.iter()
                .filter_map(|f| f.trim().split_once(": "))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        }
        let set: std::collections::BTreeMap<String, String> = fields(&set).into_iter().collect();
        let missing: Vec<String> = fields(&config_from_env())
            .into_iter()
            .filter(|(k, v)| v == "true" && set.get(k).map(String::as_str) == Some("false"))
            .map(|(k, _)| k)
            .collect();
        assert!(
            missing.is_empty(),
            "the engine turns these on by default and the oracle's allon.txt lacks their lever (add \
             it, or the field to allon.rs and this test): {missing:?}"
        );
    }

    /// A fresh anonymous read/write mapping of `len` bytes (the test fails if mmap does).
    fn test_page(len: usize) -> *mut u8 {
        // SAFETY: an anonymous private mapping at an address of the kernel's choosing: touches
        // no existing memory.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap of {len} bytes");
        p.cast()
    }

    /// emu-11: the PE side marks a commit or reset with bit 63 of the size (XT_FLUSH_IF_CODE,
    /// as in pe/xtajit_abi.h); `flush_range` strips it and plain flushes pass unchanged. With
    /// write tracking on, a commit of a range without tracked code is dropped. Tracking is
    /// process-global and any test that runs `xt_init` turns it on for good, so the test turns
    /// it on itself; it stays off under `VMMATE_X86_SMC=0`, and once a translated page went
    /// untracked (sticky, `codeword::is_untracked`) every commit may matter and is kept whole.
    #[test]
    fn commit_flush_range() {
        assert!(
            include_str!("../pe/xtajit_abi.h")
                .contains("#define XT_FLUSH_IF_CODE 0x8000000000000000ull")
                && FLUSH_IF_CODE == 0x8000_0000_0000_0000
        );
        let plain = [0x1_4000_0000u64, 0x2000];
        // SAFETY: (addr, size) arrays.
        unsafe {
            assert_eq!(flush_range(plain.as_ptr()), Some((0x1_4000_0000, 0x2000)));
            vmmate_x86::jit::smc::enable();
            let commit = [0x1_4000_0000u64, 0x2000 | FLUSH_IF_CODE];
            let got = flush_range(commit.as_ptr());
            if commits_kept() {
                assert_eq!(got, Some((0x1_4000_0000, 0x2000)));
            } else {
                assert_eq!(got, None);
            }
            // emu-12 (review Low 2): the PE side clamps a plain flush's size below the flag
            // (FlushInstructionCacheHeavy's `~0 - addr`), which then passes unchanged
            let heavy = [0x1_4000_0000u64, !FLUSH_IF_CODE];
            assert_eq!(
                flush_range(heavy.as_ptr()),
                Some((0x1_4000_0000, !FLUSH_IF_CODE))
            );
        }
        for c in [
            include_str!("../pe/xtajit64.c"),
            include_str!("../pe/wowcpu.c"),
        ] {
            assert!(
                c.contains("(ULONG64)size & XT_FLUSH_IF_CODE ? ~XT_FLUSH_IF_CODE : (ULONG64)size")
            );
        }
    }

    /// #XM and #MF reach the PE side as the status, address, parameter count and MxCsr that
    /// vmmate_x86::fpx decides (audit D4): the fields raise_guest_exception reads.
    #[test]
    fn fp_fault_records() {
        use vmmate_x86::fpx;
        let mut cpu = CpuState::new();
        cpu.fault_info = 3 | 0xc000_0005 << 32;
        let st = fp_record(&mut cpu, fpx::xm_record(0x1d84, 0x1_4000_1234, false));
        assert_eq!(st, fpx::STATUS_FLOAT_DIVIDE_BY_ZERO as u64);
        assert_eq!(cpu.fault_addr, 0x1_4000_1234);
        assert_eq!(cpu.fault_info, 4 | 2 << 8 | 0x1d84 << 32);
        let st = fp_record(&mut cpu, fpx::xm_record(0x1ba8, 0x40_1234, true));
        assert_eq!(st, fpx::STATUS_FLOAT_MULTIPLE_FAULTS as u64);
        assert_eq!(
            (cpu.fault_addr, cpu.fault_info),
            (0x40_1234, 4 | 2 << 8 | 0x1ba8 << 32)
        );
        let st = fp_record(
            &mut cpu,
            fpx::mf_record(0xb884_037b, 0x40_1000, 0x40_1009, true),
        );
        assert_eq!(st, fpx::STATUS_FLOAT_DIVIDE_BY_ZERO as u64);
        assert_eq!((cpu.fault_addr, cpu.fault_info), (0x40_1000, 4));
        let st = fp_record(
            &mut cpu,
            fpx::mf_record(0x80c1_037e, 0x1000, 0x1_4000_1009, false),
        );
        assert_eq!(st, fpx::STATUS_FLOAT_STACK_CHECK as u64);
        assert_eq!((cpu.fault_addr, cpu.fault_info), (0x1_4000_1009, 4));
    }

    /// Commit markers pass whole: tracking is off (`VMMATE_X86_SMC=0`) or a page went
    /// untracked. Checked after the flush: the untracked state only ever turns on.
    fn commits_kept() -> bool {
        std::env::var("VMMATE_X86_SMC").as_deref() == Ok("0")
            || vmmate_x86::jit::codeword::is_untracked()
    }

    /// A plain flush of (NULL, 0) is the whole process
    /// (`FlushInstructionCache(process, NULL, 0)`; both PE sides pass the pair through
    /// unchanged), so it reaches `Jit::invalidate` as the range that drops everything. A commit
    /// or reset marker on (NULL, 0) is not a flush and never widens: with tracking on it is
    /// dropped (`commit_flush_range`), else it stays empty; a plain flush of size 0 at a real
    /// address stays empty too, and a null base with a size is its own range.
    #[test]
    fn null_flush_range() {
        // SAFETY: (addr, size) arrays.
        unsafe {
            let nulls = vmmate_x86::jit::NULL_FLUSHES.load(Ordering::Relaxed);
            let notifies = vmmate_x86::jit::NULL_NOTIFIES.load(Ordering::Relaxed);
            assert_eq!(
                flush_range([0u64, vmmate_x86::jit::FLUSH_ALL].as_ptr()),
                Some((0, u64::MAX))
            );
            assert!(vmmate_x86::jit::NULL_FLUSHES.load(Ordering::Relaxed) > nulls);
            assert_eq!(flush_range([0u64, 0].as_ptr()), Some((0, 0)));
            assert!(vmmate_x86::jit::NULL_NOTIFIES.load(Ordering::Relaxed) > notifies);
            vmmate_x86::jit::smc::enable();
            let got = flush_range([0u64, FLUSH_IF_CODE].as_ptr());
            if commits_kept() {
                assert_eq!(got, Some((0, 0)));
            } else {
                assert_eq!(got, None);
            }
            assert_eq!(
                flush_range([0x1_4000_0000u64, 0].as_ptr()),
                Some((0x1_4000_0000, 0))
            );
            assert_eq!(flush_range([0u64, 0x1000].as_ptr()), Some((0, 0x1000)));
        }
        assert!(
            include_str!("../pe/xtajit64.c")
                .contains("if (!addr) flush_word( NULL, XT_FLUSH_ALL );")
        );
        assert!(
            include_str!("../pe/wowcpu.c").contains("flush( addr, addr ? size : XT_FLUSH_ALL );")
        );
    }

    /// X87-CTX: cookies per fill and context address, nested fills, retirement, the #MF's own
    /// dispatch, ring overflow and the #MF repeat valve.
    #[test]
    fn x87_ctx_cookies_and_valve() {
        use super::X87Ctx;
        let mut x = X87Ctx::default();
        x.mf_raised();
        let mf = x.issue(0x1000);
        let nested = x.issue(0x800);
        assert!(mf != 0 && nested != 0 && mf != nested);
        assert_eq!(x.take(mf, 0x2000), None, "a copy elsewhere loads nothing");
        assert_eq!(x.take(nested, 0x800), Some(false), "nested: not the #MF's");
        assert_eq!(x.take(nested, 0x800), None, "retired");
        assert_eq!(x.take(mf, 0x1000), Some(true));
        assert_eq!(x.take(0x87, 0x1000), None, "garbage");

        let first = x.issue(0x1000);
        for i in 0..X87Ctx::RING as u64 {
            x.issue(0x100 * i);
        }
        assert_eq!(x.take(first, 0x1000), None, "aged out of the ring");

        let mut c = vmmate_x86::CpuState::new();
        c.x87_cw_sw = 0x0272 | (0x8084 | 3 << 11) << 16;
        c.x87_fip = 0x4000;
        for _ in 1..X87Ctx::MF_REPEATS {
            assert!(!x.mf_valve(&mut c));
        }
        assert!(x.mf_valve(&mut c), "cleared at the 4th continue");
        assert_eq!(c.x87_cw_sw, 0x0272 | (3 << 11) << 16);
        c.x87_cw_sw = 0x0272 | (0x8084 | 3 << 11) << 16;
        assert!(!x.mf_valve(&mut c), "counting starts again");
        c.x87_fip = 0x4010;
        assert!(!x.mf_valve(&mut c), "another FIP resets");
    }

    #[test]
    fn abi_offsets() {
        // pe/xtajit_abi.h mirrors these.
        let h = include_str!("../pe/xtajit_abi.h");
        for (name, v) in [
            ("XT_OFF_EXIT", abi::EXIT),
            ("XT_OFF_EXIT_ARG", abi::EXIT_ARG),
            ("XT_OFF_EMU_STACK", abi::EMU_STACK),
            ("XT_OFF_TEB", abi::TEB),
            ("XT_OFF_RIP", vmmate_x86::state::off::RIP as usize),
            ("XT_OFF_XMM", vmmate_x86::state::off::XMM as usize),
            ("XT_OFF_YMMH", vmmate_x86::state::off::YMMH as usize),
            ("XT_OFF_HOST_SP", vmmate_x86::state::off::HOST_SP as usize),
            ("XT_OFF_SAVED_SP", vmmate_x86::state::off::SAVED_SP as usize),
            ("XT_OFF_RESUME", vmmate_x86::state::off::RESUME as usize),
            (
                "XT_OFF_X87_CW_SW",
                vmmate_x86::state::off::X87_CW_SW as usize,
            ),
            ("XT_CTX_X87_COOKIE", vmmate_x86::btcpu::X87_ENV_COOKIE),
            ("XT_OFF_MXCSR", vmmate_x86::state::off::MXCSR as usize),
            ("XT_FLUSH_ALL", vmmate_x86::jit::FLUSH_ALL as usize),
            ("XT_OFF_PENDING", vmmate_x86::state::off::PENDING as usize),
            (
                "XT_OFF_OWNED",
                vmmate_x86::state::off::PENDING as usize + vmmate_x86::state::PENDING_OWNED,
            ),
            (
                "XT_OFF_PENDING_FPCR",
                vmmate_x86::state::off::PENDING as usize + vmmate_x86::state::PENDING_FPCR,
            ),
        ] {
            let line = format!("#define {name} {v}");
            assert!(h.contains(&line), "pe/xtajit_abi.h lacks `{line}`");
        }
        // the hooked MXCSR setter marks the FPCR word stale (a C file this machine cannot build)
        let line = format!(
            "#define XT_FPCR_GIVEN_STALE {:#x}u",
            vmmate_x86::state::FPCR_GIVEN_STALE
        );
        assert!(h.contains(&line), "pe/xtajit_abi.h lacks `{line}`");
        // a float fault's record (audit D4): the bit and the two fields' positions the C reads
        let line = format!("#define XT_FAULT_FP    {}", vmmate_x86::state::fault::FP);
        assert!(h.contains(&line), "pe/xtajit_abi.h lacks `{line}`");
        assert_eq!(vmmate_x86::state::fault::FP_PARAMS_SHIFT, 8);
        assert_eq!(vmmate_x86::state::fault::FP_MXCSR_SHIFT, 32);
        for src in [
            include_str!("../pe/xtajit64.c"),
            include_str!("../pe/wowcpu.c"),
        ] {
            assert!(
                src.contains("if (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) & XT_FAULT_FP)")
                    && src.contains(
                        "rec.NumberParameters = (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 8) & 3;"
                    )
                    && src.contains(
                        "rec.ExceptionInformation[1] = (ULONG)(FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 32);"
                    ),
                "raise_guest_exception must build a float fault's record from fp_record's fields"
            );
        }
        assert!(
            include_str!("../pe/xtajit64.c").contains(
                "FIELD( mxcsr, XT_OFF_PENDING_FPCR - XT_OFF_MXCSR, UINT ) = XT_FPCR_GIVEN_STALE;"
            ),
            "set_x64_information must store XT_FPCR_GIVEN_STALE (audit A2, MEDIUM-1)"
        );
        // asm in the PE sources may use literal offsets only below CpuState's x87 area (whose
        // size changes); xt_thread fields after CpuState go through XT_STR(XT_OFF_*) (a literal
        // emu_stack offset went stale when CpuState grew)
        for src in [
            include_str!("../pe/xtajit64.c"),
            include_str!("../pe/wowcpu.c"),
        ] {
            for (k, _) in src.match_indices(", #") {
                let digits: String = src[k + 3..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(v) = digits.parse::<usize>() {
                    assert!(
                        v < vmmate_x86::state::off::X87 as usize,
                        "literal xt_thread offset #{v} in pe/*.c asm: use XT_STR(XT_OFF_*)"
                    );
                }
            }
        }
    }

    /// `VMMATE_X86_XSTATE`: `1` is x64 only, `all` adds i386 (M3), anything else is off.
    #[test]
    fn xstate_switch_values() {
        assert_eq!(xstate_parse(None), (false, false));
        assert_eq!(xstate_parse(Some("0")), (false, false));
        assert_eq!(xstate_parse(Some("1")), (true, false));
        assert_eq!(xstate_parse(Some("all")), (true, true));
        assert_eq!(xstate_parse(Some(" ALL ")), (true, true));
        assert_eq!(xstate_parse(Some("yes")), (false, false));
        // the default profile has AVX: the i386 features follow the switch only
        assert_eq!(xstate_for(false), 3);
        assert_eq!(xstate_for(true), 7);
    }

    /// ThreadTerm's leak path (a YMM holder never released): the thread is unregistered and
    /// counted, and its state stays readable.
    #[test]
    fn thread_term_leak_unregisters_and_keeps_memory() {
        let mut p = ThreadParams {
            teb: 0x5eed_0000,
            emu_stack: 0,
            thread: 0,
        };
        // SAFETY: `p` is a live ThreadParams, as the unix call expects
        unsafe { unix_thread_init(&mut p as *mut _ as *mut c_void) };
        let t = p.thread as *mut XtThread;
        assert!(PROC.threads.lock().unwrap().contains(&(t as usize)));
        let before = THREAD_LEAKS.load(Ordering::Relaxed);
        // SAFETY: `t` is this thread's state from unix_thread_init; nothing runs it
        unsafe { unix_thread_term_leak(t as *mut c_void) };
        assert!(THREAD_LEAKS.load(Ordering::Relaxed) > before);
        assert!(!PROC.threads.lock().unwrap().contains(&(t as usize)));
        // SAFETY: the leak path never frees `t` (a late holder may still read it)
        assert_eq!(unsafe { (*t).teb }, 0x5eed_0000);
    }

    /// A JIT page fault becomes STATUS_ACCESS_VIOLATION at the faulting guest instruction with
    /// the guest registers of that point; a KUSER_SHARED_DATA read at 0x7ffe0000 is redirected.
    #[test]
    fn guest_faults_and_kusd_redirect() {
        // mov rax, 0x1234 ; mov ecx, [0x7ffe0320] ; add rax, rcx ; mov rdx, [0x10] ; ud2
        let code: Vec<u8> = vec![
            0x48, 0xc7, 0xc0, 0x34, 0x12, 0x00, 0x00, // mov rax, 0x1234
            0x8b, 0x0c, 0x25, 0x20, 0x03, 0xfe, 0x7f, // mov ecx, [0x7ffe0320]
            0x48, 0x01, 0xc8, // add rax, rcx
            0x48, 0x8b, 0x14, 0x25, 0x10, 0x00, 0x00, 0x00, // mov rdx, [0x10]
            0x0f, 0x0b,
        ];
        let page = test_page(8192);
        // SAFETY: `page` is 8192 writable bytes; the code is shorter
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len()) };
        // SAFETY: the second page of the 8192-byte mapping
        let kusd = unsafe { page.add(4096) };
        // SAFETY: offset 0x320 of the mapped KUSD stand-in page; u32-aligned
        unsafe { *(kusd.add(0x320) as *mut u32) = 0x100 };
        let mut pp = ProcessParams {
            ec_bitmap: 0,
            kusd: kusd as u64,
            direct: 0,
            run: 0,
            get_context: 0,
            set_context: 0,
            flush: 0,
            resolve_x64: 0,
            x64_ret: 0,
            unprotect: 0,
            enter: 0,
            serve: 0,
            pe_lo: 0,
            pe_hi: 0,
            pf_mask: 0,
            xstate: 0,
            trace_pf: 0,
            x87_fill: 0,
            x87_load: 0,
            x87_capture: 0,
            heap_abi: 0,
            heap_alloc: 0,
            heap_free: 0,
        };
        // SAFETY: `pp` is a live ProcessParams, as the unix call expects
        unsafe { unix_process_init(&mut pp as *mut _ as *mut c_void) };
        // The test harness's own SIGSEGV handler (std's stack-overflow check) resets to SIG_DFL
        // instead of resolving the fault: no host-first chaining here (Wine's handler resolves).
        fault::set_chain_first(false);
        let mut p = ThreadParams {
            teb: 0,
            emu_stack: 0,
            thread: 0,
        };
        // SAFETY: `p` is a live ThreadParams, as the unix call expects
        unsafe { unix_thread_init(&mut p as *mut _ as *mut c_void) };
        let t = p.thread as *mut XtThread;
        // SAFETY: `t` is this thread's state from unix_thread_init; the code page is mapped
        unsafe {
            (*t).cpu.rip = page as u64;
            assert_eq!(run_past_yields(t), XT_FAULT);
            assert_eq!((*t).exit_arg, STATUS_ACCESS_VIOLATION);
            assert_eq!((*t).cpu.rip, page as u64 + 17, "faulting instruction");
            assert_eq!((*t).cpu.fault_addr, 0x10);
            assert_eq!((*t).cpu.gpr[reg::RAX], 0x1334, "state at the fault");
            assert_eq!((*t).counters.kusd_redirects, 1);
            unix_thread_term(t as *mut c_void);
            // the process-wide cache outlives the test: drop its translations of the page
            xt_flush(std::ptr::null_mut(), [page as u64, 8192].as_ptr());
            libc::munmap(page as *mut c_void, 8192);
        }
    }

    /// [`xt_run`] as the PE side calls it: again after XT_YIELD (another test's fault or
    /// suspension marks the process-wide flag).
    unsafe fn run_past_yields(t: *mut XtThread) -> u64 {
        loop {
            // SAFETY: caller's contract.
            let r = unsafe { xt_run(t) };
            if r != XT_YIELD {
                return r;
            }
        }
    }

    /// `syscall` and `int 2e` (ntdll's x64 syscall stubs) raise STATUS_EMULATION_SYSCALL with
    /// RIP after the instruction.
    #[test]
    fn syscall_stubs_raise_emulation_syscall() {
        for code in [[0x0f_u8, 0x05], [0xcd, 0x2e]] {
            let page = test_page(4096);
            // SAFETY: `page` is 4096 writable bytes
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, 2) };
            let mut p = ThreadParams {
                teb: 0,
                emu_stack: 0,
                thread: 0,
            };
            // SAFETY: `p` is a live ThreadParams, as the unix call expects
            unsafe { unix_thread_init(&mut p as *mut _ as *mut c_void) };
            let t = p.thread as *mut XtThread;
            // SAFETY: `t` is this thread's state from unix_thread_init; the code page is mapped
            unsafe {
                (*t).cpu.rip = page as u64;
                assert_eq!(run_past_yields(t), XT_FAULT);
                assert_eq!((*t).exit_arg, STATUS_EMULATION_SYSCALL);
                assert_eq!((*t).cpu.rip, page as u64 + 2);
                unix_thread_term(t as *mut c_void);
                xt_flush(std::ptr::null_mut(), [page as u64, 4096].as_ptr());
                libc::munmap(page as *mut c_void, 4096);
            }
        }
    }

    #[test]
    fn run_returns_at_ec_boundary() {
        // A guest snippet that "calls native code": with no EC bitmap nothing is native, so
        // use the fault path instead: ud2 -> STATUS_ILLEGAL_INSTRUCTION at its address.
        let code: Vec<u8> = vec![0x48, 0x31, 0xc0, 0x0f, 0x0b]; // xor rax,rax; ud2
        let page = test_page(4096);
        // SAFETY: `page` is 4096 writable bytes; the code is shorter
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len()) };
        let mut p = ThreadParams {
            teb: 0,
            emu_stack: 0,
            thread: 0,
        };
        // SAFETY: `p` is a live ThreadParams, as the unix call expects
        unsafe { unix_thread_init(&mut p as *mut _ as *mut c_void) };
        let t = p.thread as *mut XtThread;
        // SAFETY: `t` is this thread's state from unix_thread_init; the code page is mapped
        unsafe {
            (*t).cpu.rip = page as u64;
            assert_eq!(run_past_yields(t), XT_FAULT);
            assert_eq!((*t).exit_arg, STATUS_ILLEGAL_INSTRUCTION);
            assert_eq!((*t).cpu.rip, page as u64 + 3);
            unix_thread_term(t as *mut c_void);
            xt_flush(std::ptr::null_mut(), [page as u64, 4096].as_ptr());
            libc::munmap(page as *mut c_void, 4096);
        }
    }
}
