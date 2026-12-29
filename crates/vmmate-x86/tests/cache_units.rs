//! XPERF-UNITS (`Config::cache_units`): a full code cache becomes an older unit whose
//! blocks stay linked and in the table; once every unit is full the oldest unit's blocks alone
//! are dropped (FIFO). Links between units go through a veneer when they must.

use std::sync::atomic::{AtomicBool, Ordering};
use vmmate_x86::jit::{
    self, Config, JitThread, SharedJit, again_now, compile_now, force_veneers, lock_free_hit,
    replace_cache_now, units_now,
};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;
const A: u64 = 0x100;
const B: u64 = 0x200;
const EXIT: u64 = 0x300;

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

fn put(at: u64, bytes: &[u8]) {
    for (i, &c) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn jmp(at: u64, to: u64) -> [u8; 5] {
    let r = (to.wrapping_sub(at + 5) as u32).to_le_bytes();
    [0xe9, r[0], r[1], r[2], r[3]]
}

/// A: `mov eax, 1; test eax, eax; jnz B; jmp EXIT` (a conditional exit: B is a block of its
/// own); B: `add eax, 2; jmp EXIT` (eax = 3 at EXIT).
fn build(p: u64) {
    let mut a = vec![0xb8, 1, 0, 0, 0, 0x85, 0xc0];
    let r = (p + B).wrapping_sub(p + A + 13) as u32;
    a.extend_from_slice(&[0x0f, 0x85]);
    a.extend_from_slice(&r.to_le_bytes());
    a.extend_from_slice(&jmp(p + A + 13, p + EXIT));
    put(p + A, &a);
    let mut b = vec![0x83, 0xc0, 0x02];
    b.extend_from_slice(&jmp(p + B + 3, p + EXIT));
    put(p + B, &b);
}

fn run(th: &mut JitThread, p: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = p + A;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our mapping, the stack is ours.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(p + EXIT));
    cpu.gpr[0] & 0xffff_ffff
}

fn translator(units: u8) -> (u64, std::sync::Arc<SharedJit>) {
    let p = anon();
    build(p);
    let j = SharedJit::new(Config {
        cache_units: units,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    (p, j)
}

/// The cache holding host `h` (index into `units_now`'s live list, 0 = current).
fn unit_of(j: &SharedJit, h: usize) -> Option<usize> {
    units_now(&j.lock())
        .0
        .iter()
        .position(|&(lo, hi)| h >= lo && h < hi)
}

fn host_of(j: &SharedJit, rip: u64) -> usize {
    j.lock()
        .block_hosts()
        .into_iter()
        .find(|b| b.0 == rip)
        .map(|b| b.1)
        .expect("translated")
}

#[test]
fn a_full_cache_becomes_a_unit_whose_blocks_stay() {
    let (p, j) = translator(3);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p), 3);
    replace_cache_now(&mut j.lock());
    let (live, retired) = units_now(&j.lock());
    assert_eq!((live.len(), retired), (2, 0));
    let hosts = (host_of(&j, p + A), host_of(&j, p + B));
    for _ in 0..3 {
        assert_eq!(run(&mut th, p), 3);
    }
    assert_eq!(
        (host_of(&j, p + A), host_of(&j, p + B)),
        hosts,
        "nothing translated again"
    );
    assert_eq!(
        unit_of(&j, host_of(&j, p + A)),
        Some(1),
        "in the older unit"
    );
    assert!(
        lock_free_hit(&th, p + A).is_some(),
        "an older unit's block is entered without the lock"
    );
}

#[test]
fn links_between_units_go_through_veneers_and_the_oldest_unit_goes() {
    let (p, j) = translator(3);
    force_veneers(&mut j.lock(), true);
    assert!(
        compile_now(&mut j.lock(), p + A),
        "A alone in the first unit"
    );
    replace_cache_now(&mut j.lock());
    let v0 = jit::VENEERS.load(Ordering::Relaxed);
    let mut th = JitThread::new(j.clone());
    // B is translated into the second unit, and A's exit linked to it through a veneer
    for _ in 0..4 {
        assert_eq!(run(&mut th, p), 3);
    }
    assert_eq!(unit_of(&j, host_of(&j, p + A)), Some(1));
    assert_eq!(unit_of(&j, host_of(&j, p + B)), Some(0));
    assert!(
        jit::VENEERS.load(Ordering::Relaxed) > v0,
        "the link from A to B crossed units"
    );
    // two more units: the first (A's) is evicted, B's stays
    replace_cache_now(&mut j.lock());
    replace_cache_now(&mut j.lock());
    let (live, retired) = units_now(&j.lock());
    assert_eq!((live.len(), retired), (3, 1), "A's unit evicted");
    assert_eq!(unit_of(&j, host_of(&j, p + B)), Some(2), "B kept");
    let b = host_of(&j, p + B);
    assert_eq!(run(&mut th, p), 3);
    assert_eq!(host_of(&j, p + B), b, "B kept");
    assert_eq!(
        unit_of(&j, host_of(&j, p + A)),
        Some(0),
        "A translated again, into the current cache"
    );
    assert_eq!(again_now(&j.lock()).1, 1, "counted as translated again");
    // B dropped: its links undone, A's new slot among them; the evicted slot is forgotten
    assert!(j.lock().invalidate(p + B, 1));
    assert_eq!(run(&mut th, p), 3);
}

#[test]
fn live_caches_stay_bounded_under_fifo() {
    let (p, j) = translator(2);
    let mut th = JitThread::new(j.clone());
    for k in 0..10 {
        assert_eq!(run(&mut th, p), 3, "after rotation {k}");
        replace_cache_now(&mut j.lock());
        let (live, retired) = units_now(&j.lock());
        assert!(live.len() <= 2, "{} live after {k}", live.len());
        assert_eq!(retired, k, "one retired per rotation after the first");
    }
    assert_eq!(run(&mut th, p), 3);
}

#[test]
fn runners_keep_right_results_through_rotations_and_evictions() {
    let (p, j) = translator(3);
    force_veneers(&mut j.lock(), true);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        for _ in 0..3 {
            let (j, stop) = (j.clone(), &stop);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::Relaxed) {
                    assert_eq!(run(&mut th, p), 3);
                }
            });
        }
        for _ in 0..40 {
            replace_cache_now(&mut j.lock());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let (live, retired) = units_now(&j.lock());
    assert_eq!((live.len(), retired), (3, 38));
}
