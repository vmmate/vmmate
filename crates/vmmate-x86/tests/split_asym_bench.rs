//! split_asym microbench, ignored: run it by hand with
//! `cargo test --release -p vmmate-x86 --test split_asym_bench -- --ignored --nocapture --test-threads=1`.
//!
//! (a) The stop: one thread inside a run makes split locked RMWs (`mem::rmw` across 16
//! bytes, under `split_lock_exact`, so each one stops the world) beside N = 0, 8, 32, 64 other
//! threads inside a run with their in-emulator byte clear and blocked in a host wait (a condvar:
//! the crate's stand-in for Wine threads in WaitForSingleObject). With split_asym on, every stop
//! makes each of them run a barrier; off is `SPLIT_ASYM_SKIP` (the stopper without the barrier,
//! as before Z6). Per arm: the time of one split locked operation (one stop and its release),
//! mean, p50 and p99, the barriers per stop and the operations per second. Arms interleave
//! (ABBA per round), 3 rounds.
//!
//! (b) The native-return path: a loop of native calls and returns shaped as the transfer stubs'
//! (into native: the byte cleared; the call; back: the byte set, then the DMB or not, then the
//! kick byte's load), with an empty callee and with one that makes four stores; ns per call and
//! return with and without the DMB. Inline ARM64EC calls through the real stubs run in this
//! crate's tests on Linux only (tests/split_lock_native.rs), so this is the stubs' sequence
//! alone, on the host the bench runs on.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vmmate_x86::jit::Config;
use vmmate_x86::{CpuState, Emulator, Mode, mem, testkit};

/// A thread inside a run with its byte clear, blocked on `gate` until it reads true.
fn blocked(gate: Arc<(Mutex<bool>, Condvar)>, ready: Arc<AtomicU64>) {
    let mut cpu = Box::new(CpuState::new());
    let _inside = mem::Inside::enter(&mut cpu).expect("the switch is on");
    cpu.set_pending_byte(1, 0);
    ready.fetch_add(1, Ordering::SeqCst);
    let (m, cv) = &*gate;
    let mut done = m.lock().unwrap();
    while !*done {
        done = cv.wait(done).unwrap();
    }
}

struct Arm {
    mean: f64,
    p50: f64,
    p99: f64,
    barriers_per_stop: f64,
    ops_per_sec: f64,
}

/// `ops` split locked increments on this thread (inside a run) beside `n` blocked threads.
fn stop_arm(n: usize, asym: bool, ops: usize) -> Arm {
    mem::SPLIT_ASYM_SKIP.store(!asym, Ordering::SeqCst);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let ready = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let (g, r) = (gate.clone(), ready.clone());
            std::thread::spawn(move || blocked(g, r))
        })
        .collect();
    while ready.load(Ordering::SeqCst) < n as u64 {
        std::thread::sleep(Duration::from_millis(1));
    }
    // (every waiter asleep in the kernel)
    std::thread::sleep(Duration::from_millis(20));
    let mut cpu = Box::new(CpuState::new());
    let inside = mem::Inside::enter(&mut cpu).expect("the switch is on");
    let word = Box::new([0u64; 4]);
    let at = word.as_ptr() as u64 + 14;
    let read = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let (s0, t0, b0, f0) = (
        read(&mem::SPLIT_STOPS),
        read(&mem::SPLIT_STOP_TIMEOUTS),
        read(&mem::SPLIT_ASYM_BARRIERS),
        read(&mem::SPLIT_ASYM_FAILS),
    );
    let mut times = Vec::with_capacity(ops);
    let all = Instant::now();
    for _ in 0..ops {
        let t = Instant::now();
        // SAFETY: four bytes of `word` across its 16-byte boundary.
        unsafe { mem::rmw(at, 4, |v| v.wrapping_add(1)) };
        times.push(t.elapsed().as_nanos() as f64);
    }
    let total = all.elapsed().as_secs_f64();
    let (stops, timeouts, barriers, fails) = (
        read(&mem::SPLIT_STOPS) - s0,
        read(&mem::SPLIT_STOP_TIMEOUTS) - t0,
        read(&mem::SPLIT_ASYM_BARRIERS) - b0,
        read(&mem::SPLIT_ASYM_FAILS) - f0,
    );
    drop(inside);
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    for t in threads {
        t.join().expect("blocked thread");
    }
    mem::SPLIT_ASYM_SKIP.store(false, Ordering::SeqCst);
    // SAFETY: the threads are done.
    let v = unsafe { (at as *const u32).read_unaligned() };
    assert_eq!(v as usize, ops, "split increments");
    assert_eq!(stops as usize, ops, "every split lock stopped the world");
    assert_eq!(timeouts, 0, "stops that waited for a blocked thread");
    assert_eq!(fails, 0, "failed barriers");
    times.sort_by(f64::total_cmp);
    Arm {
        mean: times.iter().sum::<f64>() / ops as f64,
        p50: times[ops / 2],
        p99: times[ops * 99 / 100],
        barriers_per_stop: barriers as f64 / stops as f64,
        ops_per_sec: ops as f64 / total,
    }
}

#[test]
#[ignore = "microbench, run by hand"]
fn stop_latency_with_blocked_threads() {
    let _g = testkit::lock();
    mem::set_split_stop_rate(u32::MAX);
    let _ = Emulator::with_config(
        Mode::Jit,
        Config {
            split_asym: true,
            ..Config::default()
        },
    );
    assert!(mem::split_lock_exact(), "split_lock_exact on");
    assert!(
        mem::split_asym(),
        "split_asym on (the host has the barrier)"
    );
    const OPS: usize = 2000;
    // (warm-up)
    let _ = stop_arm(8, true, 200);
    let _ = stop_arm(8, false, 200);
    println!("bench: n asym round mean_us p50_us p99_us barriers_per_stop ops_per_s");
    for round in 0..3 {
        for n in [0usize, 8, 32, 64] {
            let order = if (round + n / 8) % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            };
            for asym in order {
                let a = stop_arm(n, asym, OPS);
                println!(
                    "bench: n={n} asym={} round={round} mean={:.2} p50={:.2} p99={:.2} barriers/stop={:.2} ops/s={:.0}",
                    u8::from(asym),
                    a.mean / 1e3,
                    a.p50 / 1e3,
                    a.p99 / 1e3,
                    a.barriers_per_stop,
                    a.ops_per_sec
                );
            }
        }
    }
}

// The stubs' native-return sequence in a loop: x0 = iterations, x1 = a state word (byte 0 the
// kick byte, byte 1 the in-emulator byte), x2 = a 1 KiB scratch area for the storing callee.
macro_rules! ret_loop {
    ($p:literal, $name:literal, $callee:literal, $dmb:literal) => {
        concat!(
            ".p2align 4\n",
            ".globl ",
            $p,
            $name,
            "\n",
            $p,
            $name,
            ":\n",
            "stp x29, x30, [sp, #-16]!\n",
            "mov w3, #1\n",
            "1:\n",
            "strb wzr, [x1, #1]\n",
            "stp x29, x30, [sp, #-16]!\n",
            "bl ",
            $p,
            $callee,
            "\n",
            "ldp x29, x30, [sp], #16\n",
            "strb w3, [x1, #1]\n",
            $dmb,
            "\n",
            "ldrb w4, [x1]\n",
            "cbnz w4, 2f\n",
            "subs x0, x0, #1\n",
            "b.ne 1b\n",
            "2:\n",
            "ldp x29, x30, [sp], #16\n",
            "ret\n",
        )
    };
}

macro_rules! native_code {
    ($p:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_bench_empty:"),
            "ret",
            ".p2align 4",
            concat!($p, "vmm_bench_stores:"),
            "str x0, [x2]",
            "str x0, [x2, #256]",
            "str x0, [x2, #512]",
            "str x0, [x2, #768]",
            "ret",
            ret_loop!($p, "vmm_bench_ret_dmb", "vmm_bench_empty", "dmb ish"),
            ret_loop!($p, "vmm_bench_ret_nodmb", "vmm_bench_empty", "nop"),
            ret_loop!($p, "vmm_bench_ret_dmb_st", "vmm_bench_stores", "dmb ish"),
            ret_loop!($p, "vmm_bench_ret_nodmb_st", "vmm_bench_stores", "nop"),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_");
#[cfg(not(target_os = "macos"))]
native_code!("");

unsafe extern "C" {
    fn vmm_bench_ret_dmb(n: u64, state: *mut u64, scratch: *mut u64);
    fn vmm_bench_ret_nodmb(n: u64, state: *mut u64, scratch: *mut u64);
    fn vmm_bench_ret_dmb_st(n: u64, state: *mut u64, scratch: *mut u64);
    fn vmm_bench_ret_nodmb_st(n: u64, state: *mut u64, scratch: *mut u64);
}

#[test]
#[ignore = "microbench, run by hand"]
fn native_return_dmb_cost() {
    type Loop = unsafe extern "C" fn(u64, *mut u64, *mut u64);
    const N: u64 = 20_000_000;
    let state = Box::new([0u64; 32]);
    let scratch = Box::new([0u64; 160]);
    let s = state.as_ptr() as *mut u64;
    let x = scratch.as_ptr() as *mut u64;
    let arms: [(&str, Loop, Loop); 2] = [
        ("empty callee", vmm_bench_ret_dmb, vmm_bench_ret_nodmb),
        (
            "4-store callee",
            vmm_bench_ret_dmb_st,
            vmm_bench_ret_nodmb_st,
        ),
    ];
    let time = |f: Loop| {
        let t = Instant::now();
        // SAFETY: the state word and scratch area are alive; the loop touches only them.
        unsafe { f(N, s, x) };
        t.elapsed().as_nanos() as f64 / N as f64
    };
    for (_, d, nd) in arms {
        time(d);
        time(nd);
    }
    println!("bench: callee round dmb_ns nodmb_ns saved_ns");
    for round in 0..5 {
        for (name, d, nd) in arms {
            let (a, b) = if round % 2 == 0 {
                let a = time(d);
                (a, time(nd))
            } else {
                let b = time(nd);
                (time(d), b)
            };
            println!(
                "bench: ret callee=\"{name}\" round={round} dmb={a:.3} nodmb={b:.3} saved={:.3}",
                a - b
            );
        }
    }
}
