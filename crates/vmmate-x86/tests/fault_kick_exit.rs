//! A thread that ends without forget_cpu (TerminateThread, a thread killed at
//! exit: its registry slot goes back through the slot guard, a thread-local destructor) waits
//! for running kickers (fault::kick_all_running) before its end completes, as forget_cpu does,
//! so no kicker writes the guest state the caller frees next. Its own test binary: the registry
//! is process-wide and the test holds every thread's end while it runs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault};
use vmmate_x86::{CpuState, Exit};

static GUARD_DONE: AtomicBool = AtomicBool::new(false);

/// Set by its destructor. Registered before the slot guard, so destroyed after it (thread-local
/// destructors run in reverse order of registration).
struct After;

impl Drop for After {
    fn drop(&mut self) {
        GUARD_DONE.store(true, Ordering::SeqCst);
    }
}

thread_local! {
    static AFTER: After = const { After };
}

#[test]
fn thread_end_waits_for_kickers() {
    fault::install_guest_faults();
    let ps = 16384;
    // SAFETY: a fresh anonymous mapping of our own for the code.
    let code = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(code, libc::MAP_FAILED);
    let code = code as u64;
    // SAFETY: inside our mapping.
    unsafe { std::ptr::write_volatile(code as *mut u8, 0x90) };
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(code + 1);
    let ran = std::sync::Arc::new(AtomicBool::new(false));
    fault::hold_kickers(true);
    let t = {
        let ran = ran.clone();
        std::thread::spawn(move || {
            AFTER.with(|_| {});
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = code;
            // SAFETY: the code lies in our mapping.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(code + 1));
            drop(th);
            // no forget_cpu: the slot goes back when the thread ends
            std::mem::forget(cpu);
            ran.store(true, Ordering::SeqCst);
        })
    };
    while !ran.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(300));
    let early = GUARD_DONE.load(Ordering::SeqCst);
    fault::hold_kickers(false);
    t.join().expect("thread");
    assert!(
        !early,
        "the thread's end released its slot and went on while a kicker was running"
    );
    assert!(GUARD_DONE.load(Ordering::SeqCst));
}
