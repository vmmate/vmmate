//! Code that patches a later instruction of its own block (packers, DRM, hot-patch stubs;
//! review J1, 2026-10-27): the store faults on the write-protected code page, smc drops the
//! block's translation, and the thread must not go on in that stale translation: the
//! patched instruction runs as written. The store comes from generated code (a MOV, REP
//! MOVSB) or from the interpreter helper (`Config::interp_only`: every instruction through it).
//! Its own test binary: smc and the fault handler are process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

fn page_size() -> usize {
    smc::page_size() as usize
}

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// Each writes the byte in RBX's low byte (or at RSI) over the immediate of `mov $1, %eax`
/// at label 1 (the same block), then adds 3.
const BODIES: &[(&str, &str)] = &[
    ("mov", "movb %bl, 1f+1(%rip)"),
    ("rep movsb", "lea 1f+1(%rip), %rdi; mov $1, %ecx; rep movsb"),
    ("xchg", "xchgb %bl, 1f+1(%rip)"),
];

#[test]
fn a_block_that_patches_itself_runs_the_new_code() {
    smc::enable();
    fault::install_guest_faults();
    let m = map();
    let src_byte = map();
    let mut stack = [0u64; 64];
    let configs = [
        ("default", Config::default()),
        (
            "unlinked",
            Config {
                link: false,
                ..Config::default()
            },
        ),
        (
            "interpreter helper",
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
    ];
    let mut failures = Vec::new();
    for (b, (what, body)) in BODIES.iter().enumerate() {
        let obj = testkit::assemble(&format!(
            ".globl _t\n_t:\n{}\n1: mov $1, %eax\nadd $3, %eax\nnop\n.globl _end\n_end:\n",
            body.replace("; ", "\n")
        ))
        .expect("assemble");
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for (k, (name, cfg)) in configs.iter().enumerate() {
            for round in 0..3u8 {
                let at = m + 0x200 * (3 * b + k) as u64 % (page_size() as u64 - 0x100);
                for (i, &c) in code.iter().enumerate() {
                    // SAFETY: inside our mapping (written before any translation of it).
                    unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
                }
                let end = at + code.len() as u64;
                let v = 7 + round;
                // SAFETY: our own mapping.
                unsafe { std::ptr::write_volatile(src_byte as *mut u8, v) };
                let j = SharedJit::new(*cfg);
                j.lock().add_exit(end);
                let mut th = JitThread::new(j.clone());
                for pass in 0..2 {
                    let mut cpu = CpuState::new();
                    cpu.rip = at;
                    cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 56;
                    cpu.gpr[reg::RBX] = v as u64;
                    cpu.gpr[reg::RSI] = src_byte;
                    // SAFETY: the code lies in our mapping, the stack is ours.
                    let e = unsafe { th.run(&mut cpu) };
                    if e != Exit::Boundary(end) || cpu.gpr[reg::RAX] != v as u64 + 3 {
                        failures.push(format!(
                            "{what} [{name}] round {round} pass {pass}: {e:?}, eax {} (stale code gives 4)",
                            cpu.gpr[reg::RAX]
                        ));
                    }
                }
                drop((th, j));
            }
        }
    }
    // SAFETY: our own mappings (no translator tracks them any more).
    unsafe {
        libc::munmap(m as *mut _, page_size());
        libc::munmap(src_byte as *mut _, page_size());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
