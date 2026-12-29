//! `Config::check_every_block` (`VMMATE_X86_GIVENUP_CHECK=all`): every block checks
//! its guest bytes at entry, so code changed with no write fault (here: smc tracking is off,
//! as for a page whose write protection was lost) is translated again instead of run stale,
//! and the stale entry is counted. Without it the old translation runs. Its own test binary:
//! smc stays off in this process.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, GIVEN_UP_STALE, JitThread, SharedJit, smc};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit};

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            smc::page_size() as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `mov $v, %eax` then a 2-byte nop at `at`; the exit is at `at + 7`.
fn emit(at: u64, v: u32) {
    let mut b = vec![0xb8];
    b.extend_from_slice(&v.to_le_bytes());
    b.extend_from_slice(&[0x66, 0x90]);
    for (i, &c) in b.iter().enumerate() {
        // SAFETY: our own mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 32];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 24;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[reg::RAX]
}

#[test]
fn every_block_checks_its_bytes_with_the_switch() {
    let audit = map();
    assert!(
        smc::audit(audit).contains("untracked"),
        "{}",
        smc::audit(audit)
    );
    for (every, after) in [(true, 2), (false, 1)] {
        let m = map();
        emit(m, 1);
        let j = SharedJit::new(Config {
            given_up_checks: every,
            check_every_block: every,
            ..Config::default()
        });
        j.lock().add_exit(m + 7);
        let mut th = JitThread::new(j.clone());
        assert_eq!(run(&mut th, m), 1);
        let before = GIVEN_UP_STALE.load(Ordering::Relaxed);
        emit(m, 2);
        assert_eq!(run(&mut th, m), after, "check_every_block {every}");
        assert_eq!(
            GIVEN_UP_STALE.load(Ordering::Relaxed) - before,
            every as u64,
            "stale entries counted"
        );
        assert_eq!(run(&mut th, m), after);
    }
}
