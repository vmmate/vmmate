//! LOCKFREE-HITS (`Config::lockfree_hits`): blocks whose indirect-table slot holds
//! another block are entered without the lock through the hit index, and link exits are deferred
//! while the lock is busy. Threads enter colliding targets while another thread rewrites and
//! invalidates them, replaces the code cache or evicts units: every run must return a value of
//! the code current between its start and its end (never another target's, never code dropped
//! before it started).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, SharedJit, force_veneers, lockfree_counts, replace_cache_now,
};
use vmmate_x86::{CpuState, Exit};

/// One test at a time in this binary (they share the host's code-cache budget).
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SIZE: usize = 0x80_0000;
const EXIT: u64 = 0x300;
const TARGETS: usize = 12;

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

/// The indirect table's hash (jit::table_hash: 262,144 direct-mapped slots since OCTANE-JIT
/// 2.1).
fn table_hash(g: u64) -> u64 {
    (g ^ (g >> 12)) & 0x3_ffff
}

/// `TARGETS` addresses in the mapping at `p` that share one table slot: the hash is linear in
/// XOR and `m << 18 | m << 6` hashes to 0 (m < 64), so `base ^ (m << 18 | m << 6)` all collide.
fn colliding(p: u64) -> Vec<u64> {
    let base = ((p + 0x3f_ffff) & !0x3f_ffff) + 0x1000;
    let v: Vec<u64> = (0..TARGETS as u64)
        .map(|m| base ^ (m << 18 | m << 6))
        .collect();
    assert!(
        v.iter()
            .all(|&g| table_hash(g) == table_hash(base) && g + 32 < p + SIZE as u64)
    );
    v
}

fn put(a: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((a + i as u64) as *mut u8, b) };
    }
}

/// At `a`: `mov eax, v; jmp a+16`; at a+16: `jmp EXIT` (a link from the first block to the second).
fn build(p: u64, a: u64, v: u32) {
    let mut c = vec![0xb8];
    c.extend_from_slice(&v.to_le_bytes());
    c.push(0xe9);
    c.extend_from_slice(&((a + 16).wrapping_sub(a + 10) as u32).to_le_bytes());
    put(a, &c);
    let mut d = vec![0xe9];
    d.extend_from_slice(&((p + EXIT).wrapping_sub(a + 21) as u32).to_le_bytes());
    put(a + 16, &d);
}

fn value(k: usize, generation: u32) -> u32 {
    k as u32 + 1000 * generation
}

fn run(th: &mut JitThread, p: u64, a: u64) -> u32 {
    let mut cpu = CpuState::new();
    cpu.rip = a;
    // SAFETY: the code lies in our mapping; it touches no memory.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(p + EXIT));
    cpu.gpr[0] as u32
}

/// Runners enter the colliding targets while one thread rewrites them (under the lock, then
/// invalidates) and replaces the cache every few rounds.
fn runners_see_current_code(lockfree: bool, units: u8) {
    let p = anon();
    let targets = colliding(p);
    for (k, &a) in targets.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = SharedJit::new(Config {
        lockfree_hits: lockfree,
        cache_units: units,
        call_cont: true,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    if units != 0 {
        force_veneers(&mut j.lock(), true);
    }
    let gens: Vec<AtomicU32> = (0..TARGETS).map(|_| AtomicU32::new(0)).collect();
    let stop = AtomicBool::new(false);
    let index_hits = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|sc| {
        for t in 0..4 {
            let (j, stop, gens, targets, index_hits) =
                (j.clone(), &stop, &gens, &targets, &index_hits);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                let mut k = t;
                while !stop.load(Ordering::Acquire) {
                    k = (k + 5) % TARGETS;
                    let g0 = gens[k].load(Ordering::Acquire);
                    let v = run(&mut th, p, targets[k]);
                    let g1 = gens[k].load(Ordering::Acquire);
                    assert!(
                        (g0..=g1 + 1).any(|g| v == value(k, g)),
                        "target {k}: {v} outside generations {g0}..={}",
                        g1 + 1
                    );
                }
                index_hits.fetch_add(lockfree_counts(&th)[1], Ordering::Relaxed);
            });
        }
        for round in 0..400u32 {
            let k = (round as usize * 7) % TARGETS;
            let g = gens[k].load(Ordering::Relaxed) + 1;
            {
                let mut jj = j.lock();
                build(p, targets[k], value(k, g));
                jj.invalidate(targets[k], 10);
            }
            gens[k].store(g, Ordering::Release);
            if round % 50 == 49 {
                replace_cache_now(&mut j.lock());
            }
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        stop.store(true, Ordering::Release);
    });
    let hits = index_hits.load(Ordering::Relaxed);
    if lockfree {
        assert!(
            hits > 0,
            "colliding targets were found through the hit index"
        );
    } else {
        assert_eq!(hits, 0, "VMMATE_X86_LOCKFREE_HITS=0: no index");
    }
}

#[test]
fn colliding_targets_stay_current_with_the_index() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    runners_see_current_code(true, 0);
}

#[test]
fn colliding_targets_stay_current_without_the_index() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    runners_see_current_code(false, 0);
}

#[test]
fn colliding_targets_stay_current_while_units_are_evicted() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    runners_see_current_code(true, 2);
}

/// One thread alone: after the first round every target is in the index, and a second round
/// finds each one without the lock although they share one table slot.
#[test]
fn a_single_thread_finds_colliding_targets_without_the_lock() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let p = anon();
    let targets = colliding(p);
    for (k, &a) in targets.iter().enumerate() {
        build(p, a, value(k, 0));
    }
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(p + EXIT);
    let mut th = JitThread::new(j.clone());
    for (k, &a) in targets.iter().enumerate() {
        assert_eq!(run(&mut th, p, a), value(k, 0));
    }
    let before = lockfree_counts(&th);
    for (k, &a) in targets.iter().enumerate() {
        assert_eq!(run(&mut th, p, a), value(k, 0));
    }
    let after = lockfree_counts(&th);
    let found = (after[0] - before[0]) + (after[1] - before[1]);
    assert!(
        after[1] > before[1],
        "the index found colliding targets: {before:?} -> {after:?}"
    );
    assert!(found as usize >= TARGETS, "{before:?} -> {after:?}");
    // a dropped target is out of the index: the next entry translates it again
    j.lock().invalidate(targets[0], 10);
    build(p, targets[0], value(0, 7));
    j.lock().invalidate(targets[0], 10);
    assert_eq!(run(&mut th, p, targets[0]), value(0, 7));
}

/// A block found through the hit index goes back into the direct-mapped table, as
/// the locked lookup puts it, so the next entry finds it in the table (generated code's
/// indirect jumps and ring misses too) instead of coming back to the dispatcher every time.
#[test]
fn an_index_hit_puts_its_block_back_into_the_table() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let p = anon();
    let t = colliding(p);
    build(p, t[0], 1);
    build(p, t[1], 2);
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(p + EXIT);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p, t[0]), 1);
    // t1's block takes the slot t0's held
    assert_eq!(run(&mut th, p, t[1]), 2);
    let c0 = lockfree_counts(&th);
    assert_eq!(run(&mut th, p, t[0]), 1);
    let c1 = lockfree_counts(&th);
    assert_eq!(
        (c1[1] - c0[1], c1[8] - c0[8]),
        (1, 1),
        "one index hit, put back: {c1:?}"
    );
    assert_eq!(run(&mut th, p, t[0]), 1);
    let c2 = lockfree_counts(&th);
    assert_eq!(
        (c2[0] - c1[0], c2[1] - c1[1]),
        (1, 0),
        "t0 not back in the table: {c2:?}"
    );
}
