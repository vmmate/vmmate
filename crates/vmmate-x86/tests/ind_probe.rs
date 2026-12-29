//! OCTANE-JIT 2.1 part 2 (`Config::ind_probe`, docs/designs/x86-smc-hold.md "2.1 part
//! 2"): the shared indirect stub probes the hit index for a target the indirect table misses and
//! enters the block it finds, with no exit to the dispatcher. Indirect jumps (`jmp rcx`) go to
//! targets that share one table slot: found from the stub once translated, never an
//! untranslated, dropped or replaced block, every run returning the code current between its
//! start and its end while another thread rewrites, drops and replaces (with no write
//! protection: the smc, null and non-canonical cases are tests/ind_probe_smc.rs, since the guest
//! fault handler turns tracking on). Its own test binary: the probe counter
//! is process-wide.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, SharedJit, ic::STUB_INDEX_HITS, lockfree_counts, replace_cache_now,
};
use vmmate_x86::{CpuState, Exit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SIZE: usize = 0x80_0000;
/// `jmp rcx`.
const L: u64 = 0x100;
const EXIT: u64 = 0x300;
const TARGETS: usize = 12;
/// lockprof's lock-free outcome of an index hit in the run loop (`lockprof::LF_INDEX`).
const LF_INDEX: usize = 1;

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// `lever` is in VMMATE_X86_LEVERS_FORCE (an off arm runs with it on then).
fn forced(lever: &str) -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.split(',').any(|l| l.trim() == lever))
}

fn anon() -> u64 {
    // SAFETY: a fresh private mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `TARGETS` addresses in the mapping at `p` that share one slot of the 18-bit table
/// (`(g ^ g >> 12) & 0x3_ffff`, linear in XOR: `m << 18 | m << 6` hashes to 0).
fn colliding(p: u64) -> Vec<u64> {
    let base = ((p + 0x3f_ffff) & !0x3f_ffff) + 0x1000;
    let h = |g: u64| (g ^ (g >> 12)) & 0x3_ffff;
    let v: Vec<u64> = (0..TARGETS as u64)
        .map(|m| base ^ (m << 18 | m << 6))
        .collect();
    assert!(
        v.iter()
            .all(|&g| h(g) == h(base) && g + 32 < p + SIZE as u64)
    );
    v
}

fn put(a: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping (never write-protected here: smc is off in this binary).
        unsafe { std::ptr::write_volatile((a + i as u64) as *mut u8, b) };
    }
}

fn rel32(from_end: u64, to: u64) -> [u8; 4] {
    (to.wrapping_sub(from_end) as u32).to_le_bytes()
}

/// The driver: `jmp rcx` at L.
fn driver(p: u64) {
    put(p + L, &[0xff, 0xe1]);
}

/// At `a`: `mov eax, v; jmp EXIT`.
fn build(p: u64, a: u64, v: u32) {
    let mut c = vec![0xb8];
    c.extend_from_slice(&v.to_le_bytes());
    c.push(0xe9);
    c.extend_from_slice(&rel32(a + 10, p + EXIT));
    put(a, &c);
}

fn value(k: usize, generation: u32) -> u32 {
    k as u32 + 1000 * generation
}

fn jit(cfg: Config, p: u64) -> std::sync::Arc<SharedJit> {
    let j = SharedJit::new(cfg);
    j.lock().add_exit(p + EXIT);
    j
}

fn probe_cfg(on: bool) -> Config {
    Config {
        ind_probe: on,
        count_ind: true,
        ..Config::default()
    }
}

/// `jmp rcx` to `target` from the driver: eax as the target left it.
fn run_ind(th: &mut JitThread, p: u64, target: u64) -> u32 {
    let mut cpu = CpuState::new();
    cpu.rip = p + L;
    cpu.gpr[1] = target;
    // SAFETY: the code lies in our mapping; it touches no memory.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(p + EXIT));
    cpu.gpr[0] as u32
}

fn hits() -> u64 {
    STUB_INDEX_HITS.load(Ordering::SeqCst)
}

/// Colliding targets translated once are entered from the stub after: the run loop's index
/// lookup sees none of them. Off: each comes back to the dispatcher's index lookup.
fn colliding_targets(on: bool) {
    let p = anon();
    driver(p);
    let t = colliding(p);
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = jit(probe_cfg(on), p);
    let mut th = JitThread::new(j.clone());
    for (k, &a) in t.iter().enumerate() {
        assert_eq!(run_ind(&mut th, p, a), value(k, 0));
    }
    let (h0, c0) = (hits(), lockfree_counts(&th));
    for _ in 0..3 {
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(run_ind(&mut th, p, a), value(k, 0));
        }
    }
    let (h1, c1) = (hits() - h0, lockfree_counts(&th)[LF_INDEX] - c0[LF_INDEX]);
    if on || forced("ind_probe") {
        // (at most one target per round finds the table: the slot holds one of them; an inline
        // cache at the jmp may take another)
        assert!(
            h1 >= 3 * (TARGETS as u64 - 2),
            "probe hits {h1}, run-loop index hits {c1}"
        );
        assert_eq!(
            c1, 0,
            "probe hits {h1}: none reached the run loop's index lookup"
        );
    } else {
        assert_eq!(h1, 0, "VMMATE_X86_IND_PROBE=0: no probe");
        assert!(c1 >= 3 * (TARGETS as u64 - 2), "run-loop index hits {c1}");
    }
}

#[test]
fn colliding_targets_are_entered_from_the_stub() {
    let _s = serial();
    colliding_targets(true);
}

#[test]
fn colliding_targets_come_back_to_the_dispatcher_without_the_probe() {
    let _s = serial();
    colliding_targets(false);
}

/// A target with no translation misses the probe and is translated by the dispatcher (the null
/// and non-canonical targets, which need the guest fault handler and so write tracking, are in
/// tests/ind_probe_smc.rs).
#[test]
fn untranslated_targets_miss_the_probe() {
    let _s = serial();
    let p = anon();
    driver(p);
    let t = colliding(p);
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = jit(probe_cfg(true), p);
    let mut th = JitThread::new(j.clone());
    for (k, &a) in t[..TARGETS - 1].iter().enumerate() {
        assert_eq!(run_ind(&mut th, p, a), value(k, 0));
    }
    let h0 = hits();
    let last = TARGETS - 1;
    assert_eq!(run_ind(&mut th, p, t[last]), value(last, 0));
    assert_eq!(hits(), h0, "an untranslated target is no probe hit");
    // the earlier targets are still found (the last one holds the table's slot)
    assert_eq!(run_ind(&mut th, p, t[0]), value(0, 0));
    assert_eq!(hits(), h0 + 1);
}

/// A cache replacement steps the index's generation: the probe finds none of the retired
/// blocks (each target is translated again by the dispatcher), then finds the new ones.
#[test]
fn a_replaced_cache_is_dead_to_the_probe() {
    let _s = serial();
    let p = anon();
    driver(p);
    let t = colliding(p);
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = jit(probe_cfg(true), p);
    let mut th = JitThread::new(j.clone());
    for _ in 0..2 {
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(run_ind(&mut th, p, a), value(k, 0));
        }
    }
    replace_cache_now(&mut j.lock());
    // rewritten before the next round: a retired block found would return generation 0
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 1));
    }
    let h0 = hits();
    for (k, &a) in t.iter().enumerate() {
        assert_eq!(run_ind(&mut th, p, a), value(k, 1));
    }
    assert_eq!(hits(), h0, "no retired block from the probe");
    for (k, &a) in t.iter().enumerate() {
        assert_eq!(run_ind(&mut th, p, a), value(k, 1));
    }
    assert!(
        hits() - h0 >= TARGETS as u64 - 2,
        "the new blocks are found"
    );
}

/// A dropped block's index entry goes with it: the probe never enters it, the dispatcher
/// translates the target's new code, and the other targets are still found.
#[test]
fn a_dropped_block_is_dead_to_the_probe() {
    let _s = serial();
    let p = anon();
    driver(p);
    let t = colliding(p);
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = jit(probe_cfg(true), p);
    let mut th = JitThread::new(j.clone());
    for _ in 0..2 {
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(run_ind(&mut th, p, a), value(k, 0));
        }
    }
    for k in [3, 7] {
        build(p, t[k], value(k, 5));
        j.lock().invalidate(t[k], 10);
        let h0 = hits();
        assert_eq!(run_ind(&mut th, p, t[k]), value(k, 5));
        assert_eq!(hits(), h0, "target {k}: its dropped block is no probe hit");
        // another target: from the probe (target k now holds the table's slot)
        let o = (k + 1) % TARGETS;
        assert_eq!(run_ind(&mut th, p, t[o]), value(o, 0));
        assert_eq!(hits(), h0 + 1);
    }
}

/// Four threads jump through the stub to the colliding targets while another rewrites and
/// drops them one at a time and replaces the cache every few rounds (a bounded loop): every
/// run returns a value of the code current between its start and its end.
#[test]
fn probing_threads_race_drops_and_replacements() {
    let _s = serial();
    let p = anon();
    driver(p);
    let t = colliding(p);
    for (k, &a) in t.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = jit(probe_cfg(true), p);
    let gens: Vec<AtomicU32> = (0..TARGETS).map(|_| AtomicU32::new(0)).collect();
    let stop = AtomicBool::new(false);
    let h0 = hits();
    std::thread::scope(|sc| {
        for n in 0..4 {
            let (j, stop, gens, t) = (j.clone(), &stop, &gens, &t);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                let mut k = n;
                while !stop.load(Ordering::Acquire) {
                    k = (k + 5) % TARGETS;
                    let g0 = gens[k].load(Ordering::Acquire);
                    let v = run_ind(&mut th, p, t[k]);
                    let g1 = gens[k].load(Ordering::Acquire);
                    assert!(
                        (g0..=g1 + 1).any(|g| v == value(k, g)),
                        "target {k}: {v} outside generations {g0}..={}",
                        g1 + 1
                    );
                }
            });
        }
        for round in 0..400u32 {
            let k = (round as usize * 7) % TARGETS;
            let g = gens[k].load(Ordering::Relaxed) + 1;
            {
                let mut jj = j.lock();
                build(p, t[k], value(k, g));
                jj.invalidate(t[k], 10);
            }
            gens[k].store(g, Ordering::Release);
            if round % 50 == 49 {
                replace_cache_now(&mut j.lock());
            }
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        stop.store(true, Ordering::Release);
    });
    assert!(hits() > h0, "the runners went through the probe");
}
