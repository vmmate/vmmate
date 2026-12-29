//! The fault handler's thread registry (512 slots, `jit/fault.rs`): a thread whose guest state
//! is freed gives its slot back (review J3, 2026-10-27: slots were never released, so after 512
//! threads a new thread's guest faults found no slot and crashed the process). 700 threads in
//! two waves, the first ending (as xtajit's thread exit does, `fault::forget_cpu`) while
//! staying alive, so every thread has its own pthread_t: each wave's page faults reach the
//! guest. Its own test binary: the fault handler is process-wide.

use std::sync::{Arc, Barrier};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault};
use vmmate_x86::{CpuState, Exit, Fault};

const WAVE: usize = 350;

#[test]
fn ended_threads_give_their_slots_back() {
    fault::install_guest_faults();
    let ps = 16384;
    // SAFETY: fresh anonymous mappings of our own: code, and a page never accessible.
    let (code, bad) = unsafe {
        let c = libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        let b = libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert!(c != libc::MAP_FAILED && b != libc::MAP_FAILED);
        (c as u64, b as u64)
    };
    // mov (%rbx), %rax; nop
    for (i, &c) in [0x48u8, 0x8b, 0x03, 0x90].iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((code + i as u64) as *mut u8, c) };
    }
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(code + 4);
    let (ended_tx, ended) = std::sync::mpsc::channel::<()>();
    // wave 1 ends (forget_cpu) and then waits, alive, until wave 2 is done
    let hold = Arc::new(Barrier::new(WAVE + 1));
    let wave = |hold: Option<Arc<Barrier>>| {
        (0..WAVE)
            .map(|_| {
                let j = j.clone();
                let hold = hold.clone();
                let ended = ended_tx.clone();
                std::thread::Builder::new()
                    .stack_size(256 << 10)
                    .spawn(move || {
                        let mut th = JitThread::new(j);
                        let mut cpu = Box::new(CpuState::new());
                        cpu.rip = code;
                        cpu.gpr[3] = bad;
                        // SAFETY: the code lies in our mapping; it reads the bad page only.
                        let e = unsafe { th.run(&mut cpu) };
                        fault::forget_cpu(&mut *cpu);
                        drop(th);
                        let _ = ended.send(());
                        if let Some(h) = hold {
                            h.wait();
                        }
                        e
                    })
                    .expect("spawn")
            })
            .collect::<Vec<_>>()
    };
    let first = wave(Some(hold.clone()));
    // wave 1 ended (its threads stay alive meanwhile)
    for _ in 0..WAVE {
        ended
            .recv()
            .expect("a wave-1 thread ended without its message");
    }
    let second = wave(None);
    for t in second {
        assert_eq!(t.join().expect("wave 2"), Exit::Fault(Fault::PageFault));
    }
    hold.wait();
    for t in first {
        assert_eq!(t.join().expect("wave 1"), Exit::Fault(Fault::PageFault));
    }
}
