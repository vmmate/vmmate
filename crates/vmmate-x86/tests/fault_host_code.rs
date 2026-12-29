//! A host fault in emulator Rust code that generated code called (outside the interpreter
//! helper's window; review J4, 2026-10-27) is not the guest's: turning it into a guest page
//! fault by a context edit skipped that code's destructors (locks and the lock depth stayed
//! held). The process must instead stop on it with a report. Run in a child process (this
//! binary again), which must die by the signal.

use vmmate_x86::CpuState;
use vmmate_x86::jit::{Config, JitThread, SharedJit, TRACE_HOOK, fault};

const CHILD: &str = "VMMATE_TEST_FAULT_HOST_CODE_CHILD";

static BAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

extern "C" fn faulting_hook() {
    let bad = BAD.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: deliberately not: the read faults (the page is never accessible).
    let v = unsafe { std::ptr::read_volatile(bad as *const u64) };
    std::hint::black_box(v);
}

fn child() {
    // meant to die of SIGBUS: no macOS crash report per run
    vmmate_x86::testkit::quiet_crash_reports();
    fault::install_guest_faults();
    // SAFETY: fresh anonymous mappings of our own: code, and a page never accessible.
    let (code, bad) = unsafe {
        let c = libc::mmap(
            std::ptr::null_mut(),
            16384,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        let b = libc::mmap(
            std::ptr::null_mut(),
            16384,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert!(c != libc::MAP_FAILED && b != libc::MAP_FAILED);
        (c as u64, b as u64)
    };
    // mov $1, %eax; nop
    for (i, &c) in [0xb8u8, 1, 0, 0, 0, 0x90].iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((code + i as u64) as *mut u8, c) };
    }
    BAD.store(bad, std::sync::atomic::Ordering::Relaxed);
    TRACE_HOOK.store(
        faulting_hook as *const () as usize,
        std::sync::atomic::Ordering::Relaxed,
    );
    let j = SharedJit::new(Config {
        trace_blocks: true,
        ..Config::default()
    });
    j.lock().add_exit(code + 6);
    let mut th = JitThread::new(j);
    let mut cpu = CpuState::new();
    cpu.rip = code;
    // SAFETY: the code lies in our mapping.
    let e = unsafe { th.run(&mut cpu) };
    println!("child: the run returned {e:?}");
}

#[test]
fn a_fault_in_emulator_code_stops_the_process() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "a_fault_in_emulator_code_stops_the_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .output()
        .expect("child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && !stdout.contains("the run returned"),
        "a host fault in Rust code became the guest's: {stdout}{stderr}"
    );
    assert!(
        stderr.contains("host fault in emulator code"),
        "no report: {stderr}"
    );
}
