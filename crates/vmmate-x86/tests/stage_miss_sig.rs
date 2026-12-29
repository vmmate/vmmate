//! T6: a SIGUSR1 that arrives while a miss is staged outside the
//! translation lock is deferred, as under the lock (the thread may hold the allocator's or
//! the staging pool's lock), and raised again when the staging ends: the handler runs once,
//! after it, and the staged block runs. Its own test binary: it installs a SIGUSR1 handler.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use vmmate_x86::jit::{Config, defer_signal, stage};
use vmmate_x86::{Emulator, Mode};

static HANDLED: AtomicU32 = AtomicU32::new(0);
/// HANDLED as the hook saw it right after raising the signal (u32::MAX: the hook never ran).
static SEEN: AtomicU32 = AtomicU32::new(u32::MAX);
static RAISED: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_usr1(sig: libc::c_int) {
    if defer_signal(sig) {
        return;
    }
    HANDLED.fetch_add(1, Ordering::SeqCst);
}

/// While the first miss is staged: SIGUSR1 to this thread.
extern "C" fn mid_stage(_rip: u64) {
    if RAISED.fetch_add(1, Ordering::SeqCst) == 0 {
        // SAFETY: a signal to ourselves, with a handler installed.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGUSR1) };
        SEEN.store(HANDLED.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

#[test]
fn a_signal_mid_stage_is_deferred_to_its_end() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    // SAFETY: a plain handler for this test binary's own signal.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_usr1 as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()), 0);
    }
    let base = image(0x5eed_0601, &corpus(8, 8), &[], 0);
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(base + EXIT as u64);
    emu.set_stage_miss(stage::CANON, true);
    stage::STAGE_HOOK.store(mid_stage as extern "C" fn(u64) as usize, Ordering::SeqCst);
    let r = call(&mut emu, base, head_rva(0), 1);
    stage::STAGE_HOOK.store(0, Ordering::SeqCst);
    assert_eq!(r, expect(0, 8));
    assert!(
        RAISED.load(Ordering::SeqCst) > 0,
        "no miss was staged: {}",
        stage::summary()
    );
    assert_eq!(
        SEEN.load(Ordering::SeqCst),
        0,
        "the handler ran inside the staging"
    );
    assert_eq!(
        HANDLED.load(Ordering::SeqCst),
        1,
        "the deferred signal never ran"
    );
}
