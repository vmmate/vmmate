//! A guest loop at the end of a page whose successor became unreadable without the emulator
//! being told (emu-9; Firefox on r13: SpiderMonkey JIT code, the main thread "spinning" in
//! `vmm_xcopy` with the translation lock held while TimerThread waited for it).
//!
//! The readable-page cache still listed the next page, so every translation attempt of the
//! loop copied across into it, faulted, failed, and the dispatcher ran one instruction in the
//! interpreter (under the lock) before trying again: a faulting copy per guest instruction,
//! forever for a loop. A failed copy now drops the cache entry: the next attempt sees the real
//! end of the code and the loop is translated. Its own test binary: the fault handlers are
//! process-wide.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, fault, xcopy};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

#[test]
fn a_stale_readable_page_does_not_make_every_translation_fault() {
    fault::install_guest_faults();
    const HP: usize = 0x4000; // host page (16 KiB)
    // SAFETY: fresh mappings of our own.
    let base = unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            2 * HP,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    };
    // 1: dec %rcx; jnz 1b  -- the last 5 bytes before the second page start 8 bytes before it
    let at = base + HP as u64 - 8;
    // SAFETY: inside the mapping.
    unsafe {
        std::ptr::write_bytes(base as *mut u8, 0x90, HP);
        std::ptr::copy_nonoverlapping([0x48u8, 0xff, 0xc9, 0x75, 0xfb].as_ptr(), at as *mut u8, 5);
    }
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(at + 5);
    // the cache learns both pages as readable, then the second goes away unannounced
    assert!(jit::code_readable(at));
    // SAFETY: our mapping.
    let r = unsafe { libc::mprotect((base + HP as u64) as *mut _, HP, libc::PROT_NONE) };
    assert_eq!(r, 0);
    assert_eq!(jit::code_avail(at), 15);
    let before = xcopy::RECOVERED.load(Ordering::Relaxed);
    let mut cpu = CpuState::new();
    cpu.rip = at;
    cpu.gpr[1] = 20_000;
    // SAFETY: the code is mapped; the loop touches no memory.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Boundary(at + 5));
    assert_eq!(cpu.gpr[1], 0);
    let faults = xcopy::RECOVERED.load(Ordering::Relaxed) - before;
    eprintln!("faulting copies {faults}, {:?}", emu.jit_stats());
    // one failed copy at most per cached page, not one per loop iteration
    assert!(faults <= 4, "{faults} faulting copies");
    let st = emu.jit_stats().unwrap();
    assert!(st.blocks >= 1, "{st:?}");
    assert!(st.dispatches < 50, "{st:?}");
}
