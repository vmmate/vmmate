//! REP string writes into translated code (review of 5cea6bca, 2026-10-28):
//! - a REP MOVSB of many iterations that reaches its own block's code mid-way (the first
//!   iterations write a page before it): the patched instruction runs as written, in generated
//!   code and through the interpreter helper;
//! - a helper REP MOVSB that patches code and then faults on an inaccessible page: the guest
//!   gets the fault, and the next helper instruction does not leave its block again (a flag
//!   left set by the first write made every later helper call an `SMC_RESUME`).
//!
//! Its own test binary: smc and the fault handler are process-wide.

use std::sync::Mutex;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, JitThread, SMC_RESUMES, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit, Fault};

/// The tests of this binary run one at a time: `SMC_RESUMES` is process-wide, and the long-REP
/// test's own resumes, counted inside the stale-flag test's window, failed it (check.sh under load,
/// integ-1031e).
static SERIAL: Mutex<()> = Mutex::new(());

fn ps() -> u64 {
    smc::page_size()
}

/// `n` pages, readable and writable, the last `none` of them never accessible.
fn map(n: u64, none: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own; then the tail's protection.
    unsafe {
        let m = libc::mmap(
            std::ptr::null_mut(),
            (n * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(m, libc::MAP_FAILED);
        if none > 0 {
            let t = m as u64 + (n - none) * ps();
            assert_eq!(
                libc::mprotect(t as *mut _, (none * ps()) as usize, libc::PROT_NONE),
                0
            );
        }
        m as u64
    }
}

fn put(at: u64, b: &[u8]) {
    for (i, &c) in b.iter().enumerate() {
        // SAFETY: inside the callers' mappings.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn configs() -> [(&'static str, Config); 2] {
    [
        ("generated code", Config::default()),
        (
            "interpreter helper",
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
    ]
}

#[test]
fn a_long_rep_reaches_its_own_block_midway() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    let mut failures = Vec::new();
    // page 0: data the first iterations write; page 1: the code, at its start
    for (name, cfg) in configs() {
        {
            let what = "rep movsb";
            for v in [7u8, 9] {
                let m = map(2, 0);
                let code = m + ps();
                // rep movsb; 1: mov $1, %eax; add $3, %eax; nop
                let body = [0xf3, 0xa4, 0xb8, 1, 0, 0, 0, 0x83, 0xc0, 0x03, 0x90];
                put(code, &body);
                let end = code + body.len() as u64;
                // 40 bytes for page 0's end, then the code's first 4 bytes again with the
                // immediate's low byte changed: 44 iterations, the code page from the 41st
                let src = map(1, 0);
                let mut bytes = vec![0x5au8; 40];
                bytes.extend_from_slice(&[0xf3, 0xa4, 0xb8, v]);
                put(src, &bytes);
                let j = SharedJit::new(cfg);
                j.lock().add_exit(end);
                let mut th = JitThread::new(j.clone());
                let mut cpu = CpuState::new();
                cpu.rip = code;
                cpu.gpr[reg::RDI] = code - 40;
                cpu.gpr[reg::RSI] = src;
                cpu.gpr[reg::RCX] = bytes.len() as u64;
                // SAFETY: the code and the data lie in our mappings.
                let e = unsafe { th.run(&mut cpu) };
                let want = v as u64 + 3;
                if e != Exit::Boundary(end) || cpu.gpr[reg::RAX] & 0xffff_ffff != want {
                    failures.push(format!(
                        "{what} [{name}] v {v}: {e:?}, eax {:#x} (want {want:#x}; stale code gives 4)",
                        cpu.gpr[reg::RAX]
                    ));
                }
                drop((th, j));
                // SAFETY: our own mappings.
                unsafe {
                    libc::munmap(m as *mut _, (2 * ps()) as usize);
                    libc::munmap(src as *mut _, ps() as usize);
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_helper_write_to_code_then_a_fault_leaves_no_stale_flag() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    // page 0: code (tracked once translated); page 1: never accessible
    let m = map(2, 1);
    let first = m + 0x100;
    // rep movsb; nop
    put(first, &[0xf3, 0xa4, 0x90]);
    let second = m + 0x200;
    // mov $5, %eax; mov %eax, %ecx; nop
    put(second, &[0xb8, 5, 0, 0, 0, 0x89, 0xc1, 0x90]);
    let src = map(1, 0);
    put(src, &[0x11; 16]);
    let j = SharedJit::new(Config {
        interp_only: true,
        ..Config::default()
    });
    j.lock().add_exit(first + 3);
    j.lock().add_exit(second + 8);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    // the last 8 bytes of page 0 (tracked: code), then page 1 (a fault)
    cpu.rip = first;
    cpu.gpr[reg::RDI] = m + ps() - 8;
    cpu.gpr[reg::RSI] = src;
    cpu.gpr[reg::RCX] = 16;
    // SAFETY: the code and the data lie in our mappings; page 1 faults as intended.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Fault(Fault::PageFault));
    assert_eq!(cpu.rip, first, "the fault is the REP MOVSB's");
    // (the interpreter's REP reports the faulting iteration's registers, as a CPU does: its
    // first 8 iterations ran, restartable; their writes, before page 1, are done: the tracked
    // code page was written)
    assert_eq!(cpu.gpr[reg::RCX], 8, "rcx");
    // SAFETY: our own mapping (page 0, readable).
    let written = unsafe { std::ptr::read_volatile((m + ps() - 8) as *const u8) };
    assert_eq!(
        written, 0x11,
        "the REP wrote the code page before the fault"
    );
    let resumes = SMC_RESUMES.load(Ordering::Relaxed);
    cpu.rip = second;
    // SAFETY: as above.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(second + 8));
    assert_eq!(cpu.gpr[reg::RCX] & 0xffff_ffff, 5);
    assert_eq!(
        SMC_RESUMES.load(Ordering::Relaxed),
        resumes,
        "a helper instruction that wrote no code left its block (a stale flag)"
    );
}
