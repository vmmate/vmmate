//! K8b: the fault registry (`jit/fault.rs`) holds more than 512 running threads (exitstress
//! children had more alive at once: "fault registry full"), and a thread that ends without
//! `forget_cpu` (TerminateThread, a thread killed at exit: xtajit's thread term never runs) gives
//! its slot back when its host thread ends. 1,100 threads alive at once fault into the guest; they
//! end without forget_cpu; then 1,100 more, also all alive at once. Its own test binary: the fault
//! handler is process-wide.

use std::sync::{Arc, Barrier};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault};
use vmmate_x86::{CpuState, Exit, Fault};

const WAVE: usize = 1100;

#[test]
fn many_threads_and_ends_without_forget() {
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
    let released0 = fault::RELEASED.load(std::sync::atomic::Ordering::Relaxed);
    for wave in 0..2 {
        // every thread of the wave has run (and holds its slot) before any of them ends
        let all = Arc::new(Barrier::new(WAVE));
        let ts = (0..WAVE)
            .map(|_| {
                let j = j.clone();
                let all = all.clone();
                std::thread::Builder::new()
                    .stack_size(128 << 10)
                    .spawn(move || {
                        let mut th = JitThread::new(j);
                        let mut cpu = Box::new(CpuState::new());
                        cpu.rip = code;
                        cpu.gpr[3] = bad;
                        // SAFETY: the code lies in our mapping; it reads the bad page only.
                        let e = unsafe { th.run(&mut cpu) };
                        all.wait();
                        drop(th);
                        // no forget_cpu: the guest state stays allocated (as an aborted thread's
                        // does) and the slot is released by the thread's end
                        std::mem::forget(cpu);
                        e
                    })
                    .expect("spawn")
            })
            .collect::<Vec<_>>();
        for t in ts {
            assert_eq!(
                t.join().expect("thread"),
                Exit::Fault(Fault::PageFault),
                "wave {wave}"
            );
        }
    }
    assert_eq!(fault::FULL.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(
        fault::RELEASED.load(std::sync::atomic::Ordering::Relaxed) - released0 >= 2 * WAVE as u64
    );
}
