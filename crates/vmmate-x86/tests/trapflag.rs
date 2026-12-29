//! The trap flag with a faulting instruction: the single-stepped instruction runs as generated
//! code, so its page fault is the guest's (an access violation at that instruction), not a
//! host crash. Its own test binary: the guest-fault handlers are process-wide.

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::fl;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

#[test]
fn single_stepped_fault_is_the_guests() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // SAFETY: a fresh mapping of our own, never accessible.
    let bad = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    // mov (%rsi),%eax; nop; nop
    let code = [0x8b, 0x06, 0x90, 0x90];
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[6] = bad + 0x10;
    cpu.flags.rflags |= fl::TF;
    // SAFETY: code and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Fault(Fault::PageFault));
    assert_eq!(cpu.rip, w.code);
    assert_eq!(cpu.fault_addr, bad + 0x10);
    // made readable, the same step completes and traps after it
    // SAFETY: our mapping.
    unsafe { libc::mprotect(bad as *mut libc::c_void, 0x4000, libc::PROT_READ) };
    // SAFETY: as above.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Fault(Fault::SingleStep));
    assert_eq!(cpu.rip, w.code + 2);
    assert_eq!(cpu.flags.rflags & fl::TF, 0);
}
