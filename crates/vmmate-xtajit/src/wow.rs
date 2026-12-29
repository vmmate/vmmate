//! i386 guests (WoW64): the unix side of `xtajit.dll`, Wine's `BTCpu*` CPU interface for
//! 32-bit processes on the native arm64 engine (docs/designs/x86-emulator.md section 8,
//! docs/designs/arm64-wine.md section 10).
//!
//! The PE side (`pe/wowcpu.c`, plain aarch64) owns the exports and the system-call loop; this
//! module owns the emulator: one [`XtThread`] per guest thread, whose `CpuState` runs in 32-bit
//! mode (`bits32`, FS = TEB32), and one translation cache per process. Guest pointers are host
//! pointers: the entitled engine maps the 32-bit address space at its real addresses.
//!
//! Guest code leaves the emulator only at the two addresses the PE side registers: the BOP
//! (system calls: 32-bit ntdll's `__wine_syscall_dispatcher` / `Wow64Transition`) and the unix
//! call opcode (`__wine_get_unix_opcode`), and on faults.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_x86::btcpu::ctx32::EXTENDED;
use vmmate_x86::btcpu::{
    Fp32Key, I386_CONTEXT_SIZE, context_from_i386, context_from_i386_regs, context_to_i386_fp,
    context_to_i386_regs, fp32_key,
};
use vmmate_x86::jit::{Config, SharedJit, Tso, fault};
use vmmate_x86::{CpuState, Emulator, mem};

use crate::{Counters, PROC, XtThread, config_from_env, trace};

static BOP: AtomicU64 = AtomicU64::new(0);
static UNIX_OP: AtomicU64 = AtomicU64::new(0);

/// The boundary counter of an i386 exit at `a`: a system call (BOP) or a unix call.
pub(crate) fn exit_counter(a: u64) -> Option<usize> {
    if a == BOP.load(Ordering::Relaxed) {
        Some(vmmate_bstats::col::BOP)
    } else if a == UNIX_OP.load(Ordering::Relaxed) {
        Some(vmmate_bstats::col::I386_UNIX)
    } else {
        None
    }
}

/// The process's i386 translation cache.
pub(crate) static JIT32: std::sync::OnceLock<std::sync::Arc<SharedJit>> =
    std::sync::OnceLock::new();

/// The i386 translator's configuration, from the `VMMATE_X86_*` switches, as `process_jit32`
/// builds it (with the hardware-TSO fallback, host FP probe and `nan_hw_env`).
#[doc(hidden)]
pub fn i386_config() -> Config {
    let mut cfg = PROC.cfg.lock().unwrap().unwrap_or_else(config_from_env);
    cfg.bits32 = true;
    cfg.nzcv_carrier = crate::nzcv_carrier_env(true).0;
    cfg.inline_ec = false;
    // no ARM64EC calls from i386 code: no ec_call counter (ec_cell stays 0 there)
    cfg.ec_count_off = 0;
    cfg.lock_spin = crate::lock_spin(|n| std::env::var(n).ok());
    if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = Tso::Rcpc;
    }
    // FPCR.FZ and AFPCR in the mode i386 threads run in, as for x64 (process_jit)
    let (inert, afpcr) = vmmate_x86::jit::probe_fp_host();
    cfg.afpcr = afpcr;
    if inert {
        cfg.afp = false;
    }
    crate::nan_hw_env(&mut cfg);
    cfg
}

fn process_jit32() -> std::sync::Arc<SharedJit> {
    JIT32
        .get_or_init(|| {
            let cfg = i386_config();
            let flagm = vmmate_x86::jit::has_flagm();
            eprintln!(
                "vmmate-x86: process config: pid {} i386 tso {:?} nzcv_carrier {} (VMMATE_X86_NZCV_CARRIER {}, FlagM {}, {}) carrier_rec {} (VMMATE_X86_CARRIER_REC {}) fscope {} exact_nan {}",
                std::process::id(),
                cfg.tso,
                if cfg.nzcv_carrier && flagm { "on" } else { "off" },
                std::env::var("VMMATE_X86_NZCV_CARRIER").unwrap_or_else(|_| "unset".into()),
                if flagm { "yes" } else { "no" },
                crate::nzcv_carrier_env(true).1,
                if cfg.carrier_rec && cfg.nzcv_carrier && flagm { "on" } else { "off" },
                std::env::var("VMMATE_X86_CARRIER_REC").unwrap_or_else(|_| "unset".into()),
                cfg.fscope,
                cfg.exact_nan,
            );
            if std::env::var_os("VMMATE_X86_NANPROBE").is_some_and(|v| v == "1") {
                vmmate_x86::jit::nanprobe::report(&format!("i386 tso {:?}", cfg.tso));
            }
            let shared = SharedJit::new(cfg);
            {
                let mut j = shared.lock();
                j.add_exit(BOP.load(Ordering::Relaxed));
                j.add_exit(UNIX_OP.load(Ordering::Relaxed));
                j.set_unit_hot(true);
                j.set_unit_t2_stop(std::env::var("VMMATE_X86_UNIT_T2STOP").as_deref() == Ok("1"));
            }
            vmmate_x86::jit::profile::set_wall_jit(&shared);
            shared
        })
        .clone()
}

/// Parameters of `unix_wow_process_init` (PE: `struct xt_wow_process_params`).
#[repr(C)]
pub struct WowProcessParams {
    /// in: the BOP and unix-call opcode addresses (below 4 GB)
    pub bop: u64,
    pub unix_op: u64,
    /// out: direct entry points
    pub run: u64,
    pub get_context: u64,
    pub set_context: u64,
    pub flush: u64,
    pub unprotect: u64,
    /// out: void (u64 image base): an i386 image was mapped (BTCpuNotifyMapViewOfSection)
    pub image_mapped: u64,
    /// out: the PF_* bits BTCpuIsProcessorFeaturePresent reports (i386: no CMPXCHG16B)
    pub pf_mask: u64,
    /// out: as `ProcessParams::trace_pf`
    pub trace_pf: u64,
    /// out: the XSTATE features i386 contexts carry: 3, or 7 (YMM0-7) with
    /// `VMMATE_X86_XSTATE=all` and an AVX profile (pe/wowcpu.c BTCpuGet/SetContext, x86-avx M3)
    pub xstate: u64,
}

/// # Safety
/// `args` points at a [`WowProcessParams`].
pub unsafe extern "C" fn unix_wow_process_init(args: *mut c_void) -> u32 {
    #[cfg(not(test))]
    crate::exit_on_panic();
    #[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
    crate::pgodump::start();
    crate::suspend::make_ready();
    crate::suspend::install();
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    let p = unsafe { &mut *(args as *mut WowProcessParams) };
    BOP.store(p.bop, Ordering::Relaxed);
    UNIX_OP.store(p.unix_op, Ordering::Relaxed);
    vmmate_bstats::unix::open_from_env(vmmate_bstats::module::XTAJIT);
    // KUSER_SHARED_DATA is at its real address in a WoW64 process (low layout)
    mem::set_kusd_redirect(0);
    *PROC.cfg.lock().unwrap() = Some(config_from_env());
    mem::set_split_stop_rate(crate::split_stop_rate());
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
    if let Ok(v) = std::env::var("VMMATE_X86_WALLPROF") {
        let mut it = v.split(',').map(|x| x.parse::<u64>().ok());
        let us = it.next().flatten().unwrap_or(1000);
        let ms = it.next().flatten().unwrap_or(10_000);
        // (a third value: sampling starts that many ms after process start, e.g. past a
        // benchmark's warm-up)
        let delay = it.next().flatten().unwrap_or(0);
        vmmate_x86::jit::profile::start_wall(us, ms, delay);
    }
    crate::profile_from_env("x86");
    crate::start_periodic_reports();
    // guest faults: Wine's emulator fault hook resolves what it can (write watches, guard
    // pages) first; the emulator turns the rest into guest exceptions
    // K5.9: the PEB word for other processes' writes (jit::codeword), before the hook
    vmmate_x86::jit::codeword::attach();
    crate::install_protect_hook();
    vmmate_x86::jit::profile::install_dump_signal();
    if !fault::install_wine_hook() {
        fault::install_guest_faults();
        fault::set_chain_first(true);
    }
    p.run = crate::xt_run as *const () as u64;
    p.get_context = xt86_get_context as *const () as u64;
    p.set_context = xt86_set_context as *const () as u64;
    p.flush = xt86_flush as *const () as u64;
    p.unprotect = crate::xt_unprotect as *const () as u64;
    p.image_mapped = xt86_image_mapped as *const () as u64;
    p.pf_mask = vmmate_x86::cpuid::pf_mask(vmmate_x86::cpuid::table(), true);
    p.xstate = crate::xstate32_features();
    p.trace_pf = if vmmate_x86::cpuid::trace_on() {
        crate::xt_trace_pf as *const () as u64
    } else {
        0
    };
    if trace() {
        eprintln!(
            "vmmate-x86: i386 process init: bop {:#x} unix op {:#x}",
            p.bop, p.unix_op
        );
    }
    0
}

/// Parameters of `unix_wow_thread_init`.
#[repr(C)]
pub struct WowThreadParams {
    pub teb: u64,
    pub teb32: u64,
    /// out
    pub thread: u64,
}

/// # Safety
/// `args` points at a [`WowThreadParams`].
pub unsafe extern "C" fn unix_wow_thread_init(args: *mut c_void) -> u32 {
    let _defer = vmmate_x86::jit::DeferSignals::new();
    vmmate_x86::mem::prepare_thread();
    // SAFETY: caller's contract.
    let p = unsafe { &mut *(args as *mut WowThreadParams) };
    let shared = process_jit32();
    let tso = shared.lock().config().tso;
    if tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        // (as unix_thread_init: the process's translations order no memory access)
        crate::tso_refused("i386 ", p.teb);
    }
    if trace() {
        eprintln!(
            "vmmate-x86: i386 thread init teb {:#x} teb32 {:#x}: tso {:?}",
            p.teb, p.teb32, tso
        );
    }
    let emu = Box::new(Emulator::with_shared(shared));
    let dbg = emu.debug_cell();
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.fs_base = p.teb32;
    // Windows starts 32-bit threads with 53-bit x87 precision
    cpu.x87_cw_sw = 0x027f;
    cpu.fpx = crate::fp_exceptions() as u8;
    let t = Box::new(XtThread {
        cpu,
        exit: 0,
        exit_arg: 0,
        emu_stack: 0,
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
        x87_ctx: crate::X87Ctx::default(),
        // SAFETY: plain query of the calling thread (this runs on the guest thread).
        mach: unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) },
        dbg,
        ec_cell: 0,
        lsus_slot: 0,
        ndll: Default::default(),
        yield_due: false,
        fp_img: [0; 512],
    });
    let t = Box::into_raw(t);
    PROC.threads.lock().unwrap().push(t as usize);
    crate::suspend::set_current(t);
    p.thread = t as u64;
    0
}

/// Fill an i386 `CONTEXT` from the guest state.
///
/// # Safety
/// `ctx` points at 0x2cc writable bytes.
pub unsafe extern "C" fn xt86_get_context(t: *mut XtThread, ctx: *mut u8) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let t = &mut *t;
        let out = &mut *(ctx as *mut [u8; I386_CONTEXT_SIZE]);
        // Every system call stores the context into the CPU area and loads it back after: the
        // FPU state rarely changed in between, and converting it is most of the cost. Skip it
        // when this CONTEXT already holds the current state (synced in full here or by a full
        // load, and the state has the same key since).
        context_to_i386_regs(&t.cpu, out);
        // the debug registers (DR6 as the last hardware breakpoint left it)
        vmmate_x86::btcpu::debug_to_context(&t.dbg.load(), out, false);
        store_fp(&mut t.fp_sync, &mut t.fp_img, &t.cpu, ctx as u64, out);
    }
}

/// WOW-FPKEEP: a system call's context load skips the floating-point
/// parts when the CONTEXT still holds what the last full store or load left there. On unless
/// `VMMATE_X86_WOW_FPKEEP=0`.
fn fp_keep() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_WOW_FPKEEP").as_deref() != Ok("0"))
}

/// Context loads whose floating-point parts were skipped ([`fp_keep`]; statistics, tests).
pub static FP_KEPT: AtomicU64 = AtomicU64::new(0);

/// The floating-point parts of [`xt86_get_context`]: written unless `sync` says the CONTEXT
/// at `ctx` already holds this state, and then their ExtendedRegisters bytes kept in `img`.
fn store_fp(
    sync: &mut (u64, Fp32Key),
    img: &mut [u8; 512],
    cpu: &CpuState,
    ctx: u64,
    out: &mut [u8; I386_CONTEXT_SIZE],
) {
    if sync.0 == ctx && sync.1.matches(cpu) {
        return;
    }
    context_to_i386_fp(cpu, out);
    *sync = (ctx, fp32_key(cpu));
    img.copy_from_slice(&out[EXTENDED..EXTENDED + 512]);
}

/// Load the state from the i386 CONTEXT `b` at `ctx` (the parts its `ContextFlags` name), the
/// floating-point parts skipped under `keep` when the CONTEXT is the one `sync` names, its
/// ExtendedRegisters bytes are still `img` and the state still has `sync`'s key: the state is
/// then the one those bytes stand for (the last full store wrote them from it, or the last full
/// load loaded it from them, and neither the guest nor a load changed it since). A system call
/// that changed the CONTEXT (NtContinue, NtSetContextThread, APCs, exception dispatch) changed
/// its bytes, or loaded another CONTEXT in between: a full load. True when skipped.
fn load_context32(
    sync: &mut (u64, Fp32Key),
    img: &mut [u8; 512],
    cpu: &mut CpuState,
    ctx: u64,
    b: &[u8; I386_CONTEXT_SIZE],
    keep: bool,
) -> bool {
    let flags = u32::from_le_bytes(b[0..4].try_into().unwrap());
    let ext = vmmate_x86::btcpu::ctx32::EXTENDED_REGISTERS;
    let full = flags & ext == ext;
    let bytes = &b[EXTENDED..EXTENDED + 512];
    if keep && full && sync.0 == ctx && img[..] == *bytes && sync.1.matches(cpu) {
        context_from_i386_regs(cpu, b);
        FP_KEPT.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    context_from_i386(cpu, b);
    *sync = if full {
        // the state is this CONTEXT's floating-point parts now
        img.copy_from_slice(bytes);
        (ctx, fp32_key(cpu))
    } else {
        Default::default()
    };
    false
}

/// Load the guest state from an i386 `CONTEXT` (the parts its `ContextFlags` name).
///
/// # Safety
/// `ctx` points at an i386 `CONTEXT`.
pub unsafe extern "C" fn xt86_set_context(t: *mut XtThread, ctx: *const u8) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    // SAFETY: caller's contract.
    unsafe {
        let t = &mut *t;
        let b = &*(ctx as *const [u8; I386_CONTEXT_SIZE]);
        let keep = fp_keep();
        load_context32(
            &mut t.fp_sync,
            &mut t.fp_img,
            &mut t.cpu,
            ctx as u64,
            b,
            keep,
        );
        if let Some(d) = vmmate_x86::btcpu::debug_from_context(b, false) {
            t.dbg.store(d);
        }
    }
}

/// Guest code in `[addr, addr+size)` may have changed.
///
/// # Safety
/// `range` points at (addr, size).
pub unsafe extern "C" fn xt86_flush(_t: *mut XtThread, range: *const u64) {
    // SAFETY: caller's contract (a commit or reset that cannot touch translations: nothing).
    let Some((a, n)) = (unsafe { crate::flush_range(range) }) else {
        return;
    };
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    if let Some(j) = JIT32.get()
        && j.lock().invalidate_flush(a, n)
    {
        crate::kick_threads();
    }
}

/// An i386 image was mapped at `base` (native system-DLL bindings, `ndll`).
pub extern "C" fn xt86_image_mapped(base: u64) {
    // host-runtime code (it allocates): a suspend signal waits until it returns (x86-emulator.md
    // 10.21: a system APC run on top of it re-entered malloc)
    let _defer = vmmate_x86::jit::DeferSignals::new();
    if base >> 32 == 0 {
        crate::ndll::image_mapped(base as u32);
    }
}

pub unsafe extern "C" fn unix_wow_process_term(_: *mut c_void) -> u32 {
    // SAFETY: as unix_process_term.
    unsafe { crate::unix_process_term(std::ptr::null_mut()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_x86::btcpu::ctx32;

    fn state() -> CpuState {
        let mut c = CpuState::new();
        c.bits32 = 1;
        c.x87_cw_sw = 0x027f;
        c.mxcsr = 0x1f80;
        c.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        c.xmm[7] = [7, 0x7000];
        c.gpr[0] = 0x1234;
        c.rip = 0x40_1000;
        c
    }

    fn ctx_of(c: &CpuState) -> Box<[u8; I386_CONTEXT_SIZE]> {
        let mut b = Box::new([0u8; I386_CONTEXT_SIZE]);
        b[0..4].copy_from_slice(&ctx32::ALL.to_le_bytes());
        vmmate_x86::btcpu::context_to_i386(c, &mut b);
        b
    }

    struct T {
        sync: (u64, Fp32Key),
        img: [u8; 512],
        cpu: CpuState,
    }

    impl T {
        fn new() -> T {
            T {
                sync: Default::default(),
                img: [0; 512],
                cpu: state(),
            }
        }
        fn store(&mut self, at: u64, b: &mut [u8; I386_CONTEXT_SIZE]) {
            context_to_i386_regs(&self.cpu, b);
            store_fp(&mut self.sync, &mut self.img, &self.cpu, at, b);
        }
        fn load(&mut self, at: u64, b: &[u8; I386_CONTEXT_SIZE], keep: bool) -> bool {
            load_context32(&mut self.sync, &mut self.img, &mut self.cpu, at, b, keep)
        }
    }

    const XMM0: usize = EXTENDED + 160;

    /// A system call that leaves the CPU area alone: the load after the store skips the FPU
    /// state and still loads the registers the call returned (EAX) and the return EIP.
    #[test]
    fn an_unchanged_context_keeps_the_fpu_state() {
        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        b[ctx32::EAX..ctx32::EAX + 4].copy_from_slice(&0xc000_0005u32.to_le_bytes());
        b[ctx32::EIP..ctx32::EIP + 4].copy_from_slice(&0x40_2000u32.to_le_bytes());
        let key = fp32_key(&t.cpu);
        assert!(t.load(0x1000, &b, true));
        assert_eq!(t.cpu.gpr[0], 0xc000_0005);
        assert_eq!(t.cpu.rip, 0x40_2000);
        assert!(key.matches(&t.cpu));
        // and the next system call's load keeps it again
        t.store(0x1000, &mut b);
        assert!(t.load(0x1000, &b, true));
    }

    /// A full load followed by another of the same bytes (a context set, then a system call
    /// that changed nothing): the second skips.
    #[test]
    fn a_load_of_the_bytes_it_loaded_keeps_the_state() {
        let mut t = T::new();
        let b = ctx_of(&state());
        assert!(!t.load(0x1000, &b, true));
        assert!(t.load(0x1000, &b, true));
    }

    /// NtContinue / NtSetContextThread: the CONTEXT's SSE bytes changed, so they are loaded.
    #[test]
    fn a_changed_context_is_loaded() {
        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        b[XMM0..XMM0 + 16].copy_from_slice(&[0xab; 16]);
        assert!(!t.load(0x1000, &b, true));
        assert_eq!(t.cpu.xmm[0], [0xabab_abab_abab_abab; 2]);
        // and the new bytes are the ones a later skip compares with
        assert!(t.load(0x1000, &b, true));
    }

    /// The state changed after the CONTEXT was taken (its key no longer matches), another
    /// CONTEXT, a CONTEXT without ExtendedRegisters, or the switch off: a full load.
    #[test]
    fn every_other_case_loads_in_full() {
        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        t.cpu.xmm[7] = [0, 0];
        assert!(!t.load(0x1000, &b, true));
        assert_eq!(t.cpu.xmm[7], [7, 0x7000]);

        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        assert!(!t.load(0x2000, &b, true));

        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        assert!(!t.load(0x1000, &b, false));

        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        t.store(0x1000, &mut b);
        let mut c = b.clone();
        c[0..4].copy_from_slice(&(ctx32::ALL & !0x20).to_le_bytes());
        assert!(!t.load(0x1000, &c, true));
        // (a load without ExtendedRegisters forgets the sync: the next one is full)
        assert!(!t.load(0x1000, &b, true));
    }

    /// The skip leaves the state exactly as a full load of the same bytes does (x87 values,
    /// tags and TOP included): a load is a function of the bytes alone.
    #[test]
    fn a_skip_equals_the_full_load() {
        let mut t = T::new();
        let mut b = ctx_of(&t.cpu);
        // two x87 registers pushed: TOP 6, tags for R6 and R7
        b[EXTENDED + 2..EXTENDED + 4].copy_from_slice(&(6u16 << 11).to_le_bytes());
        b[EXTENDED + 4] = 0xc0;
        b[EXTENDED + 32..EXTENDED + 42].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x3f]);
        b[EXTENDED + 48..EXTENDED + 58].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0xc0, 0x00, 0x40]);
        assert!(!t.load(0x1000, &b, true));
        t.cpu.gpr[0] = 0;
        assert!(t.load(0x1000, &b, true));
        let mut full = T::new();
        full.cpu.xmm[3] = [3, 3];
        assert!(!full.load(0x1000, &b, false));
        assert!(!full.load(0x1000, &b, false));
        assert!(fp32_key(&full.cpu).matches(&t.cpu));
        assert_eq!(t.cpu.x87.top, 6);
    }
}
