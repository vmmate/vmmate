//! A thread that holds a translator's lock and faults on a page the smc table tracks (a
//! backpatch, a native landing, an HInst decode; review J2, 2026-10-27): the smc fault path
//! must not take the owners' locks, which it would wait on forever (or abort on, re-locking a
//! mutex it holds). It declines (the fault is the host's). Its own test binary: smc and the
//! fault handler are process-wide.

use std::time::{Duration, Instant};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

#[test]
fn the_lock_holder_is_declined_not_deadlocked() {
    smc::enable();
    fault::install_guest_faults();
    let ps = smc::page_size() as usize;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    let at = m as u64 + 0x80;
    // mov $5, %eax; nop
    for (i, &c) in [0xb8u8, 5, 0, 0, 0, 0x90].iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(at + 6);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = at;
    // SAFETY: the code lies in our mapping (it uses no stack).
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(at + 6));
    assert_eq!(cpu.gpr[0], 5);
    // the page is tracked now; a lock holder's write fault there
    let (tx, rx) = std::sync::mpsc::channel();
    let j2 = j.clone();
    std::thread::spawn(move || {
        let _g = j2.lock();
        // SAFETY: a call as the handler makes it (no access is retried here).
        let r = unsafe { smc::on_fault_access(at, true) };
        let _ = tx.send(r);
    });
    let t0 = Instant::now();
    let r = rx.recv_timeout(Duration::from_secs(10));
    assert_eq!(
        r,
        Ok(false),
        "the smc fault path waited on (or failed over) the lock its thread holds ({:?})",
        t0.elapsed()
    );
    // and without the lock the write is resolved as before
    let w = at + 1;
    // SAFETY: inside our mapping: the write faults (tracked) and is resolved by smc.
    unsafe { std::ptr::write_volatile(w as *mut u8, 6) };
    cpu.rip = at;
    // SAFETY: as above.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(at + 6));
    assert_eq!(cpu.gpr[0], 6);
}

const CHILD: &str = "VMMATE_TEST_SMC_LOCK_HOLDER_CHILD";

/// The child: a lock holder writes to a tracked page through a real fault. Declined by smc,
/// the fault is the host's: the child dies by the signal (it hung before).
fn child() {
    // meant to die of SIGBUS: no macOS crash report per run
    vmmate_x86::testkit::quiet_crash_reports();
    smc::enable();
    fault::install_guest_faults();
    let ps = smc::page_size() as usize;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    let at = m + 0x80;
    for (i, &c) in [0xb8u8, 5, 0, 0, 0, 0x90].iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(at + 6);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = at;
    // SAFETY: the code lies in our mapping.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(at + 6));
    let _g = j.lock();
    println!("child: writing under the lock");
    // SAFETY: deliberately: a write fault on the tracked page while holding the lock.
    unsafe { std::ptr::write_volatile((at + 1) as *mut u8, 6) };
    println!("child: the write went through");
}

#[test]
fn a_real_fault_of_the_lock_holder_does_not_hang() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    let mut c = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "a_real_fault_of_the_lock_holder_does_not_hang",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("child");
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = c.try_wait().expect("wait") {
            break Some(s);
        }
        if t0.elapsed() > Duration::from_secs(30) {
            // (our own child)
            let _ = c.kill();
            let _ = c.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut out = String::new();
    use std::io::Read as _;
    let _ = c.stdout.take().map(|mut s| s.read_to_string(&mut out));
    let status = status.unwrap_or_else(|| panic!("the lock holder's fault hung: {out}"));
    assert!(out.contains("writing under the lock"), "{out}");
    assert!(
        !status.success() && !out.contains("went through"),
        "{status:?} {out}"
    );
}
