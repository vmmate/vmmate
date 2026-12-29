//! A guest fault inside a split locked operation (an operand across a 16-byte boundary, which
//! mem::cas_split serializes with a striped spin lock): the instruction faults with nothing
//! held and nothing written, as on x86, so a later split locked operation on the same stripe
//! does not hang. Page-size aware: the operand crosses a real page edge
//! (16 KiB on Apple Silicon macOS, 4 KiB on Linux), and every mprotect is checked.

#![cfg(target_arch = "aarch64")]

use std::time::Duration;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn page() -> u64 {
    // SAFETY: plain libc query.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    assert!(p >= 0x1000, "sysconf(_SC_PAGESIZE) = {p}");
    p as u64
}

/// A fresh mapping of four pages, page-aligned (left mapped: a hung thread of a failed run may
/// still touch it; code runs from one too, as guest code would).
fn region() -> u64 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4 * page() as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

fn protect(addr: u64, prot: i32) {
    // SAFETY: one page of a region this test mapped.
    let rc = unsafe { libc::mprotect(addr as *mut libc::c_void, page() as usize, prot) };
    assert_eq!(
        rc,
        0,
        "mprotect({addr:#x}): {}",
        std::io::Error::last_os_error()
    );
}

/// `src` run once by the JIT under `cfg` from a fresh emulator with RSI = `rsi`, on another thread: its exit,
/// or None when it has not finished within 20 s.
fn run_bounded(cfg: Config, src: &str, rsi: u64) -> Option<Exit> {
    let obj = testkit::assemble(&format!(".globl _f\n_f:\n{src}\n_fe:\n")).expect("assemble");
    let code = obj.text[obj.sym("f")..obj.sym("fe")].to_vec();
    let entry = region();
    // SAFETY: the fresh region's first bytes.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), entry as *mut u8, code.len()) };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(entry + code.len() as u64);
        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[6] = rsi;
        cpu.gpr[1] = 0x1122_3344;
        // SAFETY: the code reads and writes only the region.
        let e = unsafe { emu.run(&mut cpu) };
        let _ = tx.send(e);
    });
    rx.recv_timeout(Duration::from_secs(20)).ok()
}

/// Each locked read-modify-write form on a dword (a qword for CMPXCHG8B) 2 (4) bytes before
/// the first page's end, whose second page is read-only: a page fault, the operand unchanged;
/// then a split `lock incl` on the same stripe (0x3fe: (offset >> 4) % 64 is 63 for both)
/// finishes. In the JIT (which runs such operands in the interpreter helper) and with every
/// instruction in the helper (`interp_only`; the plain interpreter takes no host fault).
#[test]
fn a_fault_in_a_split_locked_operation_holds_nothing() {
    fault_holds_nothing(false);
}

/// The same with Config::split_lock_exact (review REV-x86abi3-f3b5 H1): a fault in the stopped
/// world's operation left the stop raised, and every emulated thread hung at its next block
/// entry. The write probe before the stop leaves with nothing raised; a plain run on another
/// thread and a later split lock both finish.
#[test]
fn a_fault_in_an_exact_split_locked_operation_stops_nothing() {
    fault_holds_nothing(true);
}

fn fault_holds_nothing(exact: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let ps = page();
    let base = region();
    let (dword, qword) = (ps - 2, ps - 4);
    let stripe = |a: u64| (a >> 4) % 64;
    assert_eq!(stripe(base + dword), stripe(base + 0x3fe));
    assert_eq!(stripe(base + qword), stripe(base + 0x3fe));
    let mut bad = Vec::new();
    let jit = Config {
        split_lock_exact: exact,
        ..Config::default()
    };
    let helper = Config {
        interp_only: true,
        ..jit
    };
    for (who, cfg) in [("JIT", jit), ("helper", helper)] {
        for src in [
            format!("lock incl {dword:#x}(%rsi)"),
            format!("lock addl $5,{dword:#x}(%rsi)"),
            format!("lock cmpxchg %ecx,{dword:#x}(%rsi)"),
            format!("lock xadd %ecx,{dword:#x}(%rsi)"),
            format!("xchg %ecx,{dword:#x}(%rsi)"),
            format!("lock btsl $3,{dword:#x}(%rsi)"),
            format!("lock cmpxchg8b {qword:#x}(%rsi)"),
        ] {
            let around = base + ps - 0x10;
            // SAFETY: the region's own first page.
            unsafe { std::ptr::write_bytes(around as *mut u8, 0x5a, 0x10) };
            // SAFETY: the region's own second page.
            unsafe { std::ptr::write_bytes((base + ps) as *mut u8, 0x5a, 0x10) };
            protect(base + ps, libc::PROT_READ);
            let first = run_bounded(cfg, &src, base);
            protect(base + ps, libc::PROT_READ | libc::PROT_WRITE);
            // SAFETY: as above.
            let after = unsafe { std::slice::from_raw_parts(around as *const u8, 0x20) }.to_vec();
            if !matches!(first, Some(Exit::Fault(Fault::PageFault))) {
                bad.push(format!("{who} {src}: {first:?}, a CPU: a page fault"));
            }
            if after.iter().any(|&b| b != 0x5a) {
                bad.push(format!("{who} {src}: wrote before its fault: {after:x?}"));
            }
            if run_bounded(cfg, "nop", base).is_none() {
                bad.push(format!("{who} {src}: a later plain run hung"));
                break;
            }
            if run_bounded(cfg, "lock incl 0x3fe(%rsi)", base).is_none() {
                bad.push(format!(
                    "{who} {src}: a later split lock on the same stripe hung"
                ));
                break;
            }
        }
    }
    assert!(bad.is_empty(), "page size {ps:#x}:\n{}", bad.join("\n"));
}
