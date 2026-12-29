//! `Config::split_asym` on every host: a split locked operation's stop makes
//! each thread whose in-emulator byte reads clear (native code) run a barrier
//! (`mem::all_stopped`) and still does not wait for it, and a thread that died with its record
//! still showing it inside a run (no destructor ran) counts as gone, not as a failure.
//!
//! Its own test binary: on macOS a thread ends itself with __bsdthread_terminate (no TLS
//! destructor runs; macOS refuses thread_terminate on a pthread, KERN_NOT_SUPPORTED), its
//! record, state and pthread leaked.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use vmmate_x86::jit::Config;
use vmmate_x86::mem;
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn __bsdthread_terminate(
        stack: *mut libc::c_void,
        size: usize,
        port: libc::mach_port_t,
        sem: libc::mach_port_t,
    ) -> libc::c_int;
}

/// A fresh 16 KiB anonymous mapping, left mapped (guest code never shares a page with the
/// test's own data once the JIT write-protects it).
fn page() -> u64 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

/// `n` split `lock incl` of the dword at `at` (crossing 16 bytes) in a fresh JIT emulator made
/// with split_asym on this thread.
fn split_incs(at: u64, n: u64) {
    let obj = testkit::assemble(".globl _f\n_f:\n1: lock incl (%rsi)\ndec %r8\njnz 1b\n_fe:\n")
        .expect("assemble");
    let text = &obj.text[obj.sym("f")..obj.sym("fe")];
    let entry = page();
    // SAFETY: the fresh page.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), entry as *mut u8, text.len()) };
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            split_asym: true,
            ..Config::default()
        },
    );
    emu.add_exit(entry + text.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = entry;
    cpu.gpr[6] = at;
    cpu.gpr[8] = n;
    // SAFETY: the code touches only the counter.
    let e = unsafe { emu.run(&mut cpu) };
    assert!(matches!(e, Exit::Boundary(_)), "{e:?}");
}

/// A thread inside a run with its byte clear, as ec_call leaves it while native code runs,
/// until `done`; `tx` told once it is there.
fn in_native(tx: mpsc::Sender<()>, done: &'static AtomicBool) {
    let cpu = Box::leak(Box::new(CpuState::new()));
    let _inside = mem::Inside::enter(cpu).expect("the switch is on");
    cpu.set_pending_byte(1, 0);
    tx.send(()).unwrap();
    while !done.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn a_stop_barriers_threads_in_native_code_and_counts_a_dead_one_gone() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    if !mem::split_asym_ready() {
        eprintln!("no barrier on this host (membarrier missing): nothing to test");
        return;
    }
    let _ = Emulator::with_config(
        Mode::Jit,
        Config {
            split_asym: true,
            ..Config::default()
        },
    );
    assert!(mem::split_asym(), "the process mode is on");
    static DONE: AtomicBool = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel();
    let native = {
        let tx = tx.clone();
        std::thread::spawn(move || in_native(tx, &DONE))
    };
    rx.recv().unwrap();
    // a thread that dies in native code: no destructor runs, its record keeps the byte
    #[cfg(target_vendor = "apple")]
    {
        let doomed = std::thread::spawn(move || {
            let cpu = Box::leak(Box::new(CpuState::new()));
            std::mem::forget(mem::Inside::enter(cpu).expect("the switch is on"));
            cpu.set_pending_byte(1, 0);
            tx.send(()).unwrap();
            // SAFETY: ends this thread at once (it holds no lock); its stack, state, record and
            // pthread are leaked.
            let e = unsafe { __bsdthread_terminate(std::ptr::null_mut(), 0, 0, 0) };
            panic!("__bsdthread_terminate returned {e}");
        });
        rx.recv().unwrap();
        std::mem::forget(doomed);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    #[cfg(not(target_vendor = "apple"))]
    drop(tx);
    let counter = page() + 0x0e;
    let read = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let (s0, t0, b0, d0, f0) = (
        read(&mem::SPLIT_STOPS),
        read(&mem::SPLIT_STOP_TIMEOUTS),
        read(&mem::SPLIT_ASYM_BARRIERS),
        read(&mem::SPLIT_ASYM_DEAD),
        read(&mem::SPLIT_ASYM_FAILS),
    );
    const N: u64 = 200;
    std::thread::spawn(move || split_incs(counter, N))
        .join()
        .expect("split thread");
    let (stops, timeouts, barriers, dead, fails) = (
        read(&mem::SPLIT_STOPS) - s0,
        read(&mem::SPLIT_STOP_TIMEOUTS) - t0,
        read(&mem::SPLIT_ASYM_BARRIERS) - b0,
        read(&mem::SPLIT_ASYM_DEAD) - d0,
        read(&mem::SPLIT_ASYM_FAILS) - f0,
    );
    DONE.store(true, Ordering::SeqCst);
    native.join().expect("native thread");
    eprintln!(
        "{N} split locks: {stops} stops, {timeouts} timed out, {barriers} barriers, {dead} gone, {fails} failed"
    );
    // SAFETY: the threads are done.
    let v = unsafe { (counter as *const u32).read_unaligned() };
    assert_eq!(v, N as u32);
    assert_eq!(timeouts, 0, "stops that waited for a thread in native code");
    assert_eq!(fails, 0, "failed barriers");
    assert!(stops >= N, "{stops} stops");
    if cfg!(target_vendor = "apple") {
        assert!(
            barriers >= 2 * N,
            "a barrier per thread in native code per stop"
        );
        assert!(dead >= N, "the dead thread counted gone at every stop");
    } else {
        assert!(barriers >= N, "a membarrier per stop");
    }
}
