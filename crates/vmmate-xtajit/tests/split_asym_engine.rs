//! split_asym under the engine's own configuration (x64_config: every switch the engine reads
//! from its environment, split_lock_exact on and split_asym turned on by its `=1`): locked operations
//! across 16-byte boundaries in a loop, the JIT against the interpreter, beside a thread inside
//! a run whose in-emulator byte is clear (as in native code), which every stop then makes run
//! a barrier instead of waiting for it.

use std::sync::atomic::{AtomicBool, Ordering};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{CpuState, Emulator, Mode, mem};

#[test]
fn engine_config_split_locks() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    if std::env::var_os("VMMATE_X86_SPLIT_ASYM").is_none() {
        assert!(
            !vmmate_xtajit::x64_config().split_asym,
            "split_asym ships default off in the engine"
        );
    }
    // SAFETY: this binary's only test, before it starts any thread.
    unsafe { std::env::set_var("VMMATE_X86_SPLIT_ASYM", "1") };
    let cfg = vmmate_xtajit::x64_config();
    assert!(cfg.split_lock_exact, "split_lock_exact is on in the engine");
    assert!(
        cfg.split_asym,
        "split_asym is on with VMMATE_X86_SPLIT_ASYM=1"
    );
    let _ = Emulator::with_config(Mode::Jit, cfg);
    static DONE: AtomicBool = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    let native = std::thread::spawn(move || {
        let mut cpu = Box::new(CpuState::new());
        let _inside = mem::Inside::enter(&mut cpu).expect("the switch is on");
        cpu.set_pending_byte(1, 0);
        tx.send(()).unwrap();
        while !DONE.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    rx.recv().unwrap();
    let src = "_p:\nmov $300,%ecx\n1: lock incl 14(%rbx)\nlock addw $3,31(%rbx)\nmov $5,%eax\n\
               lock xaddl %eax,46(%rbx)\nadd %eax,%edx\ndec %ecx\njnz 1b\n_e:\n";
    let obj = testkit::assemble(src).expect("assemble");
    let d = vec![0u8; 4096];
    let case = Case {
        name: "split_asym",
        code: obj.func("p"),
        data: &d,
        snap: testkit::random_snap(&mut Rng(7), d.len() as u64),
        flag_mask: 0x8d5,
    };
    let read = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let (s0, t0, b0, f0) = (
        read(&mem::SPLIT_STOPS),
        read(&mem::SPLIT_STOP_TIMEOUTS),
        read(&mem::SPLIT_ASYM_BARRIERS),
        read(&mem::SPLIT_ASYM_FAILS),
    );
    let run = |mode| {
        let (mut s, out) = testkit::run_emulated(&case, mode, cfg).expect("run");
        // (the upper word carries run marks)
        s.mxcsr &= 0xffff_ffff;
        (s, out)
    };
    let jit = run(Mode::Jit);
    let (stops, timeouts, barriers, fails) = (
        read(&mem::SPLIT_STOPS) - s0,
        read(&mem::SPLIT_STOP_TIMEOUTS) - t0,
        read(&mem::SPLIT_ASYM_BARRIERS) - b0,
        read(&mem::SPLIT_ASYM_FAILS) - f0,
    );
    let interp = run(Mode::Interp);
    DONE.store(true, Ordering::SeqCst);
    native.join().expect("native thread");
    eprintln!("jit: {stops} stops, {timeouts} timed out, {barriers} barriers, {fails} failed");
    let word = |o: usize, n: usize| {
        let mut b = [0u8; 4];
        b[..n].copy_from_slice(&jit.1[o..o + n]);
        u32::from_le_bytes(b)
    };
    assert_eq!((word(14, 4), word(31, 2), word(46, 4)), (300, 900, 1500));
    let diff = testkit::diff(&jit, &interp, case.flag_mask);
    assert!(diff.is_empty(), "jit vs interpreter: {diff}");
    assert_eq!(
        timeouts, 0,
        "stops that waited for the thread in native code"
    );
    assert_eq!(fails, 0, "failed barriers");
    assert!(stops >= 900, "{stops} stops");
    if mem::split_asym_ready() {
        assert!(
            barriers >= stops,
            "a barrier per stop for the thread in native code"
        );
    }
}
