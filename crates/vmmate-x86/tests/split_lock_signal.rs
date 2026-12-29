//! Split locked operations from native code (jit::hostatomic, run from
//! Wine's SIGBUS hook) against stops. A native caller, possibly in a signal handler on a thread
//! that never emulated, takes the striped lock alone: no stop, no allocation, no thread-local
//! made. A stopper takes the same stripe, so a native operation on the same bytes is never lost
//! against a stopped one.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use vmmate_x86::jit::Config;
use vmmate_x86::jit::hostatomic::{Insn, Op, Regs};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, mem, testkit};

/// A fresh 16 KiB mapping, unmapped on drop: guest code, or the counters.
struct Page {
    p: u64,
}

impl Page {
    fn new(bytes: &[u8]) -> Page {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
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
        assert!(bytes.len() < 0x4000);
        // SAFETY: the fresh page.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
        Page { p: p as u64 }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; nothing uses it any more.
        unsafe { libc::munmap(self.p as *mut libc::c_void, 0x4000) };
    }
}

/// The dword the signal handler adds to, and the old value it saw.
static AT: AtomicU64 = AtomicU64::new(0);
static OLD: AtomicU64 = AtomicU64::new(u64::MAX);

/// LDADD w2, w3, [x1] on a dword across a 16-byte boundary, as Wine's SIGBUS hook hands it to
/// hostatomic (x1 = the address, x2 = 1, x3 gets the old value).
extern "C" fn on_usr2(_sig: libc::c_int) {
    let mut r: Regs = [0; 32];
    r[1] = AT.load(Ordering::Relaxed);
    r[2] = 1;
    let i = Insn::Rmw {
        op: Op::Add,
        size: 4,
        rs: 2,
        rt: 3,
        rn: 1,
    };
    // SAFETY: x1 points at a live dword of the test's page.
    unsafe { vmmate_x86::jit::hostatomic::run(&i, &mut r) };
    OLD.store(r[3], Ordering::Relaxed);
}

/// hostatomic in a signal handler on a thread that never emulated, with the switch on: the
/// operation is done (old value back, one added), through the stripe alone (no stop, counted
/// as unstopped), and the thread's thread-locals were not made in the handler
/// (`jit::signals_ready` stays false: no DeferSignals, no record allocated).
#[test]
fn a_native_split_lock_in_a_signal_handler_takes_the_stripe_alone() {
    let _g = testkit::lock();
    mem::set_split_lock_exact(true);
    let page = Page::new(&[]);
    let at = page.p + 0x1e;
    // SAFETY: the page holds the dword.
    unsafe { (at as *mut u32).write_unaligned(41) };
    AT.store(at, Ordering::Relaxed);
    let stops = mem::SPLIT_STOPS.load(Ordering::Relaxed);
    let unstopped = mem::SPLIT_UNSTOPPED.load(Ordering::Relaxed);
    let takes = mem::REC_TAKES.load(Ordering::Relaxed);
    std::thread::spawn(|| {
        assert!(!vmmate_x86::jit::signals_ready(), "a fresh thread");
        // SAFETY: a handler for SIGUSR2 in this test binary, raised on this thread only and put
        // back before the thread ends.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            let mut old: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_usr2 as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            assert_eq!(libc::sigaction(libc::SIGUSR2, &sa, &mut old), 0);
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGUSR2), 0);
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &old, std::ptr::null_mut()),
                0
            );
        }
        assert!(
            !vmmate_x86::jit::signals_ready(),
            "the handler made no thread-locals of the emulator"
        );
    })
    .join()
    .expect("thread");
    assert_eq!(OLD.load(Ordering::Relaxed), 41);
    // SAFETY: as above; the thread is done.
    assert_eq!(unsafe { (at as *const u32).read_unaligned() }, 42);
    assert_eq!(mem::SPLIT_STOPS.load(Ordering::Relaxed), stops, "no stop");
    assert!(mem::SPLIT_UNSTOPPED.load(Ordering::Relaxed) > unstopped);
    assert_eq!(
        mem::REC_TAKES.load(Ordering::Relaxed),
        takes,
        "no stopper record taken in the handler"
    );
}

/// A split locked operation that leaves inside a run between taking its stripe and letting it
/// go (a guest fault in its write: here its function panics) holds the stripe and the stop;
/// both are let go at the run's exit (`mem::Inside` dropped) or, when the run never returns,
/// at the thread's end. Then a native split locked
/// operation on the same 16-byte unit completes instead of spinning for good.
#[test]
fn a_stripe_a_faulted_split_lock_left_is_let_go() {
    let _g = testkit::lock();
    mem::set_split_lock_exact(true);
    mem::set_split_stop_rate(u32::MAX);
    let page = Page::new(&[]);
    let at = page.p + 0x3e;
    for (what, run_returns) in [("the run's exit", true), ("the thread's end", false)] {
        std::thread::spawn(move || {
            let mut cpu = CpuState::new();
            let inside = mem::Inside::enter(&mut cpu);
            assert!(inside.is_some(), "the switch is on");
            let r = std::panic::catch_unwind(|| {
                // SAFETY: the dword is in the live page.
                unsafe { mem::rmw(at, 4, |_| panic!("a fault in the write")) }
            });
            assert!(r.is_err());
            if run_returns {
                drop(inside);
            } else {
                std::mem::forget(inside);
            }
        })
        .join()
        .expect("thread");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: as above.
            let (old, _) = unsafe { mem::rmw_native(at, 4, |o| o.wrapping_add(1)) };
            tx.send(old).ok();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "{what}: the stripe stayed held"
        );
    }
}

/// One round: an emulated thread runs `lock incl` on a dword across a 16-byte boundary `n`
/// times (each a stop under the switch, or the stripe alone over the rate) while a native thread
/// adds 1 to the same dword `n` times through `mem::rmw_native` (the stripe alone, as
/// hostatomic). Returns the increments lost.
fn round(mode: Mode, n: u64) -> u64 {
    let obj = testkit::assemble(".globl _a\n_a:\n1: lock incl (%rsi)\ndec %r8\njnz 1b\n_ae:\n")
        .expect("assemble");
    let data = Page::new(&[]);
    let dword = data.p + 0x2e;
    let code = Page::new(&obj.text[obj.sym("a")..obj.sym("ae")]);
    let len = (obj.sym("ae") - obj.sym("a")) as u64;
    let barrier = Arc::new(Barrier::new(2));
    let b = barrier.clone();
    let entry = code.p;
    let emulated = std::thread::spawn(move || {
        let mut emu = Emulator::with_config(mode, Config::default());
        emu.add_exit(entry + len);
        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[6] = dword;
        cpu.gpr[8] = n;
        b.wait();
        // SAFETY: the code reads and writes only the dword.
        let exit = unsafe { emu.run(&mut cpu) };
        assert!(matches!(exit, Exit::Boundary(_)), "{exit:?}");
    });
    barrier.wait();
    for _ in 0..n {
        // SAFETY: the dword is in the live data page.
        unsafe { mem::rmw_native(dword, 4, |o| o.wrapping_add(1)) };
    }
    emulated.join().expect("emulated thread");
    drop(code);
    // SAFETY: both threads are done.
    let v = unsafe { (dword as *const u32).read_unaligned() } as u64;
    (2 * n).wrapping_sub(v)
}

/// HIGH-1 (a): a stopper also takes the stripe, so a native split locked operation on the same
/// bytes is never lost against a stopped one (the stopper does not stop native threads), in the
/// interpreter and the JIT, with stops and over the stop rate (stripe against stripe).
#[test]
fn a_stopped_split_lock_and_a_native_one_lose_nothing() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    mem::set_split_lock_exact(true);
    let n = 20_000;
    let mut bad = Vec::new();
    for (rate, what) in [(u32::MAX, "stops"), (10, "over the rate")] {
        mem::set_split_stop_rate(rate);
        let stops = mem::SPLIT_STOPS.load(Ordering::Relaxed);
        let capped = mem::SPLIT_RATE_CAPPED.load(Ordering::Relaxed);
        for (who, mode) in [("interpreter", Mode::Interp), ("JIT", Mode::Jit)] {
            let lost = round(mode, n);
            eprintln!("split_lock_signal {who:<11} {what:<13} {n} x 2 increments: lost {lost}");
            if lost != 0 {
                bad.push(format!("{who} {what}: lost {lost}"));
            }
        }
        assert!(
            mem::SPLIT_STOPS.load(Ordering::Relaxed) > stops,
            "{what}: stopped"
        );
        if rate != u32::MAX {
            assert!(
                mem::SPLIT_RATE_CAPPED.load(Ordering::Relaxed) > capped,
                "{what}: capped"
            );
        }
    }
    mem::set_split_stop_rate(u32::MAX);
    assert!(bad.is_empty(), "increments lost:\n{}", bad.join("\n"));
}
