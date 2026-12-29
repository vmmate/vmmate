//! [`SharedJit::flush_may_matter`] (xtajit's `VMMATE_X86_FLUSH_FAST=1`): a flush of a range
//! with no translation is decided without the translation lock; a range holding one, a flush
//! of the whole process and a check overlapping a lock holder are not. Its own test
//! binary: smc and the fault handler are process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;

fn anon() -> u64 {
    // SAFETY: a fresh private mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `mov eax, v; nop; nop` at `at`.
fn emit(at: u64, v: u32) {
    let b = v.to_le_bytes();
    for (i, &c) in [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
        .iter()
        .enumerate()
    {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

#[test]
fn only_a_flush_of_code_or_one_racing_a_lock_holder_needs_the_lock() {
    smc::enable();
    fault::install_guest_faults();
    let (code, data) = (anon(), anon());
    emit(code + 0x100, 1);
    let shared = SharedJit::new(Config::default());
    shared.lock().add_exit(code + 0x107);
    let mut th = JitThread::new(shared.clone());
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = code + 0x100;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our mapping, the stack is ours.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(code + 0x107));
    assert!(smc::tracked(code + 0x100), "{}", smc::audit(code + 0x100));
    let far = shared.flush_may_matter(data, SIZE as u64);
    let near = shared.flush_may_matter(code + 0x100, 7);
    let all = shared.flush_may_matter(0, u64::MAX);
    let g = shared.lock();
    let held = shared.flush_may_matter(data, SIZE as u64);
    drop(g);
    assert!(
        !far && near && all && held,
        "data range matters {far} (false), code range {near}, whole process {all}, under a lock holder {held} (all three true)"
    );
}
