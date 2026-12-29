//! A full code cache is replaced and the old one stays mapped: room for many retired caches
//! (a large game filled 32 in about 12 minutes, and the 33rd's registration panicked with
//! the translation lock held), and the drops that filled a cache
//! counted by cause (`Jit::churn`, logged at each replacement).

use vmmate_x86::jit::{
    CHURN_FLUSH, CHURN_OTHER, CHURN_SMC, Config, JitThread, SharedJit, again_now, churn_now,
    invalidate_written_now, replace_cache_now,
};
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

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our mapping, the stack is ours.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(rip + 7));
    cpu.gpr[0] & 0xffff_ffff
}

#[test]
fn forty_replacements_keep_running_and_churn_is_counted_per_cache() {
    let code = anon();
    emit(code + 0x100, 1);
    let shared = SharedJit::new(Config::default());
    shared.lock().add_exit(code + 0x107);
    let mut th = JitThread::new(shared.clone());
    assert_eq!(run(&mut th, code + 0x100), 1);
    assert!(
        shared.lock().invalidate(code + 0x100, 7),
        "the block was dropped"
    );
    let (churn, _) = churn_now(&shared.lock());
    assert!(
        churn[CHURN_FLUSH].0 > 0 && churn[CHURN_FLUSH].1 == 1 && churn[CHURN_SMC] == (0, 0),
        "a flush's drop counts under flush: {churn:?}"
    );
    assert_eq!(churn[CHURN_OTHER], (0, 0));
    // a write's drop counts under smc
    assert_eq!(run(&mut th, code + 0x100), 1);
    invalidate_written_now(&mut shared.lock(), code + 0x100, 1);
    let (churn, _) = churn_now(&shared.lock());
    assert!(
        churn[CHURN_SMC].1 == 1 && churn[CHURN_SMC].0 > 0 && churn[CHURN_FLUSH].1 == 1,
        "a write's drop counts under smc: {churn:?}"
    );
    for k in 0..40 {
        replace_cache_now(&mut shared.lock());
        emit(code + 0x100, k + 2);
        shared.lock().invalidate(code + 0x100, 7);
        assert_eq!(
            run(&mut th, code + 0x100),
            k as u64 + 2,
            "after replacement {k}"
        );
    }
    let (churn, retired) = churn_now(&shared.lock());
    assert_eq!(retired, 40);
    // the same entry, translated again in each new cache: counted as again, not as new
    replace_cache_now(&mut shared.lock());
    assert_eq!(
        again_now(&shared.lock()),
        (0, 0),
        "reset by the replacement"
    );
    emit(code + 0x100, 41);
    shared.lock().invalidate(code + 0x100, 7);
    assert_eq!(run(&mut th, code + 0x100), 41);
    let again = again_now(&shared.lock());
    assert!(
        again.1 == 1 && again.0 > 0,
        "an entry of the cache before, translated again: {again:?}"
    );
    let other = anon();
    emit(other + 0x100, 7);
    shared.lock().add_exit(other + 0x107);
    assert_eq!(run(&mut th, other + 0x100), 7);
    assert_eq!(again_now(&shared.lock()).1, 1, "a new entry is not counted");
    assert!(
        churn[CHURN_FLUSH].1 <= 1,
        "the counts start again with each cache: {churn:?}"
    );
}
