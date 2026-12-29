//! Engine-level (`xt_run`) tests for KUSER_SHARED_DATA (`0x7ffe_0000`) writes under Wine's
//! xtajit run loop:
//! - Plain stores and `REP STOSD` into KUSD fault with `fault::WRITE`, bypass the KUSD
//!   interpreter-redirect arm (`kusd_redirects == 0`), and return `STATUS_ACCESS_VIOLATION` with
//!   exact `RIP`, `RDI`, `RCX`, and an untouched redirect target.
//! - Read-modify-write instructions (`add [KUSD+8], eax`, `xchg`, `lock cmpxchg`) whose JIT load
//!   or LSE atomic faults with `WRITE == 0` re-run inside `vmmate_x86::jit::step_in_window`,
//!   which catches the interpreter's KUSD write fault as a guest `STATUS_ACCESS_VIOLATION`
//!   (write) with exact state and an untouched redirect target — no host crash and no loop.
//! - Reads from KUSD keep returning the redirect target's bytes.
//!
//! Its own test binary: `unix_process_init`, the guest-fault handler, and `KUSD_TARGET` are
//! process-wide.

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use vmmate_x86::CpuState;
use vmmate_x86::jit::fault;
use vmmate_x86::mem;
use vmmate_x86::state::{fault as flt, fl, reg};
use vmmate_xtajit::{
    Counters, ProcessParams, ThreadParams, XT_FAULT, XT_YIELD, XtThread, unix_process_init,
    unix_thread_init, unix_thread_term, xt_flush, xt_run,
};

const STATUS_ACCESS_VIOLATION: u64 = 0xc000_0005;
const STATUS_ILLEGAL_INSTRUCTION: u64 = 0xc000_001d;

static SERIAL: Mutex<()> = Mutex::new(());
static KUSD_PAGE: OnceLock<(u64, Vec<u8>)> = OnceLock::new();

fn map_page(len: usize) -> *mut u8 {
    // SAFETY: fresh anonymous RW mapping owned by this test.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as *mut u8
}

fn read_bytes(at: u64, n: u64) -> Vec<u8> {
    // SAFETY: inside caller's readable mapping.
    (0..n)
        .map(|i| unsafe { std::ptr::read_volatile((at + i) as *const u8) })
        .collect()
}

fn init_process() -> (u64, &'static [u8]) {
    let (target, sentinel) = KUSD_PAGE.get_or_init(|| {
        let sentinel: Vec<u8> = (0..0x1000u64)
            .map(|i| ((i.wrapping_mul(41).wrapping_add(17)) & 0xff) as u8)
            .collect();
        let page = map_page(0x1000);
        // SAFETY: `page` is 4096 writable bytes; lives for the duration of the test binary.
        unsafe { std::ptr::copy_nonoverlapping(sentinel.as_ptr(), page, sentinel.len()) };
        let mut pp = ProcessParams {
            ec_bitmap: 0,
            kusd: page as u64,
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
        // SAFETY: `pp` is a live `ProcessParams` as expected by `unix_process_init`.
        unsafe { unix_process_init(&mut pp as *mut _ as *mut c_void) };
        // Rust's test harness SIGSEGV handler resets to SIG_DFL instead of resolving faults.
        fault::set_chain_first(false);
        (page as u64, sentinel)
    });
    (*target, sentinel.as_slice())
}

unsafe fn run_past_yields(t: *mut XtThread) -> u64 {
    loop {
        // SAFETY: caller's contract (`t` is a live `XtThread` initialized on this thread).
        let r = unsafe { xt_run(t) };
        if r != XT_YIELD {
            return r;
        }
    }
}

fn run_snippet(
    code: &[u8],
    prep: impl FnOnce(&mut XtThread),
) -> (u64, u64, CpuState, Counters, u64) {
    let page = map_page(0x4000);
    // SAFETY: `page` is 16 KiB writable; `code` is much shorter.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len()) };
    let base = page as u64;

    let mut p = ThreadParams {
        teb: 0,
        emu_stack: 0,
        thread: 0,
    };
    // SAFETY: `p` is a live `ThreadParams`.
    unsafe { unix_thread_init(&mut p as *mut _ as *mut c_void) };
    let t = p.thread as *mut XtThread;
    // SAFETY: `t` is this thread's state from `unix_thread_init`; `page` is mapped code.
    let (exit, exit_arg, cpu, counters) = unsafe {
        (*t).cpu.rip = base;
        prep(&mut *t);
        let exit = run_past_yields(t);
        let exit_arg = (*t).exit_arg;
        let cpu = (*t).cpu.clone();
        let counters = (*t).counters;
        unix_thread_term(t as *mut c_void);
        xt_flush(std::ptr::null_mut(), [base, 0x4000].as_ptr());
        libc::munmap(page as *mut c_void, 0x4000);
        (exit, exit_arg, cpu, counters)
    };
    (exit, exit_arg, cpu, counters, base)
}

#[test]
fn plain_store_to_kusd_faults_without_rerun() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (target, sentinel) = init_process();

    // 1. Register-indirect store: nop; mov [rdi], eax; ud2
    {
        let code = [0x90, 0x89, 0x07, 0x0f, 0x0b];
        let addr = mem::KUSD + 8;
        let (exit, arg, cpu, counters, base) = run_snippet(&code, |t| {
            t.cpu.gpr[reg::RDI] = addr;
            t.cpu.gpr[reg::RCX] = 0x1122_3344;
            t.cpu.gpr[reg::RAX] = 0xdead_beef;
        });
        assert_eq!(exit, XT_FAULT);
        assert_eq!(arg, STATUS_ACCESS_VIOLATION);
        assert_eq!(cpu.rip, base + 1, "RIP at mov [rdi], eax");
        assert_eq!(cpu.fault_addr, addr);
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "must be a write AV");
        assert_eq!(cpu.gpr[reg::RDI], addr);
        assert_eq!(cpu.gpr[reg::RCX], 0x1122_3344);
        assert_eq!(counters.kusd_redirects, 0, "write fault must not re-run");
        assert!(
            read_bytes(target, 0x1000) == sentinel,
            "KUSD target modified"
        );
    }

    // 2. Absolute-addressing store: nop; mov dword ptr [0x7ffe0008], eax; ud2
    {
        let code = [0x90, 0x89, 0x04, 0x25, 0x08, 0x00, 0xfe, 0x7f, 0x0f, 0x0b];
        let addr = mem::KUSD + 8;
        let (exit, arg, cpu, counters, base) = run_snippet(&code, |t| {
            t.cpu.gpr[reg::RDI] = 0x5555_6666;
            t.cpu.gpr[reg::RCX] = 0x7777_8888;
            t.cpu.gpr[reg::RAX] = 0x1234_5678;
        });
        assert_eq!(exit, XT_FAULT);
        assert_eq!(arg, STATUS_ACCESS_VIOLATION);
        assert_eq!(cpu.rip, base + 1, "RIP at mov [0x7ffe0008], eax");
        assert_eq!(cpu.fault_addr, addr);
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "must be a write AV");
        assert_eq!(cpu.gpr[reg::RDI], 0x5555_6666);
        assert_eq!(cpu.gpr[reg::RCX], 0x7777_8888);
        assert_eq!(counters.kusd_redirects, 0, "write fault must not re-run");
        assert!(
            read_bytes(target, 0x1000) == sentinel,
            "KUSD target modified"
        );
    }
}

#[test]
fn rmw_to_kusd_faults_as_guest_write_av_with_exact_state() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (target, sentinel) = init_process();

    // Cases whose JIT execution faults with WRITE == 0 (load or Apple Silicon LSE atomic
    // translation fault) and re-runs inside `step_in_window`, where the interpreter's write to
    // KUSD must be caught as a guest write STATUS_ACCESS_VIOLATION with exact state.
    let cases: [(&str, &[u8], u64); 4] = [
        (
            "add [KUSD+8], eax (abs)",
            &[0x90, 0x01, 0x04, 0x25, 0x08, 0x00, 0xfe, 0x7f, 0x0f, 0x0b],
            mem::KUSD + 8,
        ),
        (
            "add [rdi], eax",
            &[0x90, 0x01, 0x07, 0x0f, 0x0b],
            mem::KUSD + 8,
        ),
        (
            "xchg [rdi], eax",
            &[0x90, 0x87, 0x07, 0x0f, 0x0b],
            mem::KUSD + 8,
        ),
        (
            "lock cmpxchg [rdi], ecx",
            &[0x90, 0xf0, 0x0f, 0xb1, 0x0f, 0x0f, 0x0b],
            mem::KUSD + 8,
        ),
    ];

    for (name, code, addr) in cases {
        let (exit, arg, cpu, counters, base) = run_snippet(code, |t| {
            t.cpu.gpr[reg::RDI] = addr;
            t.cpu.gpr[reg::RCX] = 0x9988_7766;
            t.cpu.gpr[reg::RAX] = 0x1122_3344;
        });
        assert_eq!(exit, XT_FAULT, "{name}: exit");
        assert_eq!(arg, STATUS_ACCESS_VIOLATION, "{name}: status");
        assert_eq!(cpu.rip, base + 1, "{name}: RIP at faulting instruction");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write AV");
        assert_eq!(cpu.gpr[reg::RDI], addr, "{name}: RDI");
        assert_eq!(cpu.gpr[reg::RCX], 0x9988_7766, "{name}: RCX");
        assert_eq!(cpu.gpr[reg::RAX], 0x1122_3344, "{name}: RAX");
        assert!(
            counters.kusd_redirects <= 1,
            "{name}: must not loop (redirects={})",
            counters.kusd_redirects
        );
        assert!(
            read_bytes(target, 0x1000) == sentinel,
            "{name}: KUSD target modified"
        );
    }
}

#[test]
fn rep_stosd_into_kusd_faults_with_exact_state() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (target, sentinel) = init_process();

    // nop; rep stosd; ud2
    let code = [0x90, 0xf3, 0xab, 0x0f, 0x0b];
    for (dir, df) in [("fwd", 0u64), ("bwd", fl::DF)] {
        let addr = mem::KUSD + 0x200;
        let count = 64u64;
        let (exit, arg, cpu, counters, base) = run_snippet(&code, |t| {
            t.cpu.flags.rflags |= df;
            t.cpu.gpr[reg::RDI] = addr;
            t.cpu.gpr[reg::RCX] = count;
            t.cpu.gpr[reg::RAX] = 0x5566_7788;
        });
        assert_eq!(exit, XT_FAULT, "rep stosd {dir}: exit");
        assert_eq!(arg, STATUS_ACCESS_VIOLATION, "rep stosd {dir}: status");
        assert_eq!(cpu.rip, base + 1, "rep stosd {dir}: RIP at rep stosd");
        assert_eq!(cpu.fault_addr, addr, "rep stosd {dir}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "rep stosd {dir}: write AV");
        assert_eq!(cpu.gpr[reg::RDI], addr, "rep stosd {dir}: RDI");
        assert_eq!(cpu.gpr[reg::RCX], count, "rep stosd {dir}: RCX");
        assert_eq!(
            counters.kusd_redirects, 0,
            "rep stosd {dir}: write fault must not re-run"
        );
        assert!(
            read_bytes(target, 0x1000) == sentinel,
            "rep stosd {dir}: KUSD target modified"
        );
    }
}

#[test]
fn kusd_read_still_returns_redirect_copy() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (target, sentinel) = init_process();

    // mov ecx, [0x7ffe0320]; mov rax, [0x7ffe0008]; ud2
    let code = [
        0x8b, 0x0c, 0x25, 0x20, 0x03, 0xfe, 0x7f, // mov ecx, [0x7ffe0320]
        0x48, 0x8b, 0x04, 0x25, 0x08, 0x00, 0xfe, 0x7f, // mov rax, [0x7ffe0008]
        0x0f, 0x0b, // ud2
    ];
    let want_ecx = u32::from_le_bytes(sentinel[0x320..0x324].try_into().unwrap()) as u64;
    let want_rax = u64::from_le_bytes(sentinel[0x008..0x010].try_into().unwrap());
    let (exit, arg, cpu, counters, base) = run_snippet(&code, |_| {});
    assert_eq!(exit, XT_FAULT);
    assert_eq!(arg, STATUS_ILLEGAL_INSTRUCTION);
    assert_eq!(cpu.rip, base + 15, "RIP at ud2");
    assert_eq!(cpu.gpr[reg::RCX], want_ecx, "KUSD u32 read");
    assert_eq!(cpu.gpr[reg::RAX], want_rax, "KUSD u64 read");
    assert_eq!(counters.kusd_redirects, 2, "two KUSD reads redirected");
    assert!(
        read_bytes(target, 0x1000) == sentinel,
        "KUSD target modified"
    );
}
