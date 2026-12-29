//! A write to guest code between the decoder's read and the write protection of its pages
//! (x86-emulator.md 10.17): the translation
//! must not be published from the old bytes. Before the fix the block of the old code was
//! published and ran for good (the write had faulted nowhere). Its own test binary: smc and
//! the publish hook are process-wide.

use std::sync::atomic::{AtomicU64, Ordering};
use vmmate_x86::jit::{Config, PUBLISH_HOOK, SMC_RACES, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

static PAGE: AtomicU64 = AtomicU64::new(0);

/// The racing writer: the first time the block at the page is about to be protected, rewrite
/// its immediate (mov eax, 7 -> mov eax, 9), as another thread would.
extern "C" fn rewrite(rip: u64) {
    let p = PAGE.load(Ordering::SeqCst);
    if rip == p
        && PAGE
            .compare_exchange(p, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        // SAFETY: our own writable page, not yet protected (the hook runs before).
        unsafe { *((p + 1) as *mut u8) = 9 };
    }
}

#[test]
fn a_write_before_the_protection_is_seen() {
    smc::enable();
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    // mov eax, 7; nop; nop (then the exit)
    let code: [u8; 7] = [0xb8, 7, 0, 0, 0, 0x90, 0x90];
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    PAGE.store(m, Ordering::SeqCst);
    PUBLISH_HOOK.store(rewrite as extern "C" fn(u64) as usize, Ordering::SeqCst);
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(m + code.len() as u64);
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = m;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    PUBLISH_HOOK.store(0, Ordering::SeqCst);
    assert_eq!(e, Exit::Boundary(m + 7));
    assert_eq!(
        cpu.gpr[0], 9,
        "the block translated from the old bytes was published"
    );
    assert!(SMC_RACES.load(Ordering::Relaxed) >= 1);
    // and the code is current on later runs too
    let mut cpu = CpuState::new();
    cpu.rip = m;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
    // SAFETY: as above.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(m + 7));
    assert_eq!(cpu.gpr[0], 9);
}
