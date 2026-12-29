//! The translation lock (`SharedJit::lock`) in both forms, `Config::lock_spin` 0 (std's
//! mutex) and N (`os_unfair_lock` after N spins on Apple hosts): mutual exclusion under
//! contention, and (ignored) a host microbench of their throughput.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, SharedJit};

struct Plain(std::cell::UnsafeCell<[u64; 64]>);
// SAFETY: written only under the SharedJit's lock (the property under test).
unsafe impl Sync for Plain {}

fn shared(spin: u32) -> Arc<SharedJit> {
    SharedJit::new(Config {
        lock_spin: spin,
        ..Config::default()
    })
}

/// A held section that tears when two threads are in it: read, spin, write back + 1 over a
/// line of plain words.
fn section(p: &Plain, hold: u32) {
    // SAFETY: under the lock.
    let v = unsafe { &mut *p.0.get() };
    let x = v[0];
    for i in 0..hold {
        v[(i as usize & 63).max(1)] = v[(i as usize & 63).max(1)].wrapping_add(x);
        std::hint::spin_loop();
    }
    v[0] = x + 1;
}

fn hammer(spin: u32, threads: usize, per: u64, hold: u32) -> u64 {
    let s = shared(spin);
    let p = Arc::new(Plain(std::cell::UnsafeCell::new([0; 64])));
    let hs: Vec<_> = (0..threads)
        .map(|_| {
            let (s, p) = (s.clone(), p.clone());
            std::thread::spawn(move || {
                for _ in 0..per {
                    let _g = s.lock();
                    section(&p, hold);
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let _g = s.lock();
    // SAFETY: under the lock, every writer joined.
    unsafe { (*p.0.get())[0] }
}

#[test]
fn both_locks_exclude_under_contention() {
    for spin in [0, 1, 128] {
        assert_eq!(hammer(spin, 6, 20_000, 8), 120_000, "lock_spin {spin}");
    }
}

#[test]
fn the_lock_is_free_again_after_a_guard_drops() {
    for spin in [0, 128] {
        let s = shared(spin);
        drop(s.lock());
        let t = {
            let s = s.clone();
            std::thread::spawn(move || drop(s.lock()))
        };
        t.join().unwrap();
        drop(s.lock());
    }
}

/// `cargo test --release --test core_lock -- --ignored --nocapture`: lock throughput and CPU
/// per take, std's mutex vs the unfair lock, 2-6 threads, short and long holds with guest work
/// between takes.
#[test]
#[ignore]
fn lock_microbench() {
    let secs = std::env::var("LOCKBENCH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.5);
    for (hold, out) in [(8u32, 200u32), (32, 200), (100, 400)] {
        for threads in [1usize, 2, 4, 6] {
            for spin in [0u32, 32, 128, 512] {
                let s = shared(spin);
                let p = Arc::new(Plain(std::cell::UnsafeCell::new([0; 64])));
                let stop = Arc::new(AtomicBool::new(false));
                let ops = Arc::new(AtomicU64::new(0));
                let c0 = cpu_s();
                let t0 = std::time::Instant::now();
                let hs: Vec<_> = (0..threads)
                    .map(|t| {
                        let (s, p, stop, ops) = (s.clone(), p.clone(), stop.clone(), ops.clone());
                        std::thread::spawn(move || {
                            let mut n = 0u64;
                            let mut x = t as u64 + 1;
                            while !stop.load(Ordering::Relaxed) {
                                for _ in 0..64 {
                                    {
                                        let _g = s.lock();
                                        section(&p, hold);
                                    }
                                    for _ in 0..out {
                                        x ^= x << 13;
                                        x ^= x >> 7;
                                        x ^= x << 17;
                                    }
                                    n += 1;
                                }
                            }
                            std::hint::black_box(x);
                            ops.fetch_add(n, Ordering::Relaxed);
                        })
                    })
                    .collect();
                std::thread::sleep(std::time::Duration::from_secs_f64(secs));
                stop.store(true, Ordering::Relaxed);
                for h in hs {
                    h.join().unwrap();
                }
                let wall = t0.elapsed().as_secs_f64();
                let cpu = cpu_s() - c0;
                let n = ops.load(Ordering::Relaxed) as f64;
                println!(
                    "lockbench hold {hold:>3} out {out:>3} T {threads} spin {spin:>3}: {:>9.0} takes/s, cpu/take {:>6.0} ns, cpu {:.2}",
                    n / wall,
                    cpu / n * 1e9,
                    cpu / wall
                );
            }
        }
    }
}

fn cpu_s() -> f64 {
    // SAFETY: getrusage fills the struct.
    let mut r: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: a valid rusage to fill.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 * 1e-6;
    tv(r.ru_utime) + tv(r.ru_stime)
}
