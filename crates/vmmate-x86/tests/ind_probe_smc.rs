//! OCTANE-JIT 2.1 part 2 (`Config::ind_probe`): with write tracking and the guest fault
//! handler on, a write into a target (the smc drop of a write fault) reaches a thread that spins
//! through the shared indirect stub's probe of the hit index, and null and non-canonical targets
//! fault as the guest's with no probe hit, also where a non-canonical target's high bits give a
//! retired entry's stored key. Its own test binary: smc, the fault handler
//! and the probe counter are process-wide.

use std::sync::atomic::{AtomicBool, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, SharedJit, fault, ic::STUB_INDEX_HITS, replace_cache_now, smc,
};
use vmmate_x86::{CpuState, Exit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SIZE: usize = 0x80_0000;
/// `jmp rcx`.
const L: u64 = 0x100;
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

/// Two addresses in the mapping at `p` that share one slot of the 18-bit table
/// (`(g ^ g >> 12) & 0x3_ffff`: `m << 18 | m << 6` hashes to 0).
fn colliding(p: u64) -> [u64; 2] {
    let base = ((p + 0x3f_ffff) & !0x3f_ffff) + 0x1000;
    let t = [base ^ (2 << 18 | 2 << 6), base ^ (5 << 18 | 5 << 6)];
    let h = |g: u64| (g ^ (g >> 12)) & 0x3_ffff;
    assert!(h(t[0]) == h(t[1]) && t[1] + 32 < p + SIZE as u64);
    t
}

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

fn put(a: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping; a write-protected page faults to the smc handler, which
        // makes it writable again.
        unsafe { std::ptr::write_volatile((a + i as u64) as *mut u8, b) };
    }
}

fn rel32(from_end: u64, to: u64) -> [u8; 4] {
    (to.wrapping_sub(from_end) as u32).to_le_bytes()
}

fn hits() -> u64 {
    STUB_INDEX_HITS.load(Ordering::SeqCst)
}

/// A thread spins `jmp rcx` between two colliding targets (one of them always past the table,
/// so through the probe) until target A's immediate says stop; a write into A's page (a write
/// fault: the smc drop) must reach it: the spin ends with A's new code.
#[test]
fn an_smc_drop_reaches_a_thread_spinning_through_the_stub() {
    let _s = serial();
    let p = anon();
    put(p + L, &[0xff, 0xe1]);
    let t = colliding(p);
    // `mov eax, 0; test eax, eax; jnz EXIT; xchg rcx, rdx; jmp L`
    let spin = |a: u64| {
        let mut c = vec![0xb8, 0, 0, 0, 0, 0x85, 0xc0, 0x0f, 0x85];
        c.extend_from_slice(&rel32(a + 13, p + EXIT));
        c.extend_from_slice(&[0x48, 0x87, 0xd1, 0xe9]);
        c.extend_from_slice(&rel32(a + 21, p + L));
        put(a, &c);
    };
    let [a, b] = t;
    spin(a);
    spin(b);
    let j = SharedJit::new(Config {
        ind_probe: true,
        count_ind: true,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    let done = AtomicBool::new(false);
    let h0 = hits();
    std::thread::scope(|sc| {
        let (j, done) = (j.clone(), &done);
        let spinner = sc.spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = CpuState::new();
            cpu.rip = p + L;
            cpu.gpr[1] = a;
            cpu.gpr[2] = b;
            // SAFETY: the code lies in our mapping; it touches no memory.
            let e = unsafe { th.run(&mut cpu) };
            done.store(true, Ordering::Release);
            (e, cpu.gpr[0] as u32)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while hits() - h0 < 200 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(hits() - h0 >= 200, "the spinner goes through the probe");
        // A's immediate: stop (a write to a translated page: the smc drop)
        put(a + 1, &[1]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "the spinner never saw the write"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (e, eax) = spinner.join().unwrap();
        assert_eq!((e, eax), (Exit::Boundary(p + EXIT), 1));
    });
}

/// Null and non-canonical targets miss the probe and fault as the guest's. Right after a cache
/// replacement the sets still hold the retired generation's keys: a target whose bits 48-63 are
/// the XOR of the generations before and after gives such a key. Every
/// small XOR is tried, so the test holds whatever generation the Jit started at.
#[test]
fn null_and_non_canonical_targets_fault_with_no_probe_hit() {
    let _s = serial();
    let p = anon();
    put(p + L, &[0xff, 0xe1]);
    let base = ((p + 0x3f_ffff) & !0x3f_ffff) + 0x1000;
    let t: Vec<u64> = (0..8u64).map(|m| base ^ (m << 18 | m << 6)).collect();
    for (k, &a) in t.iter().enumerate() {
        // mov eax, k; jmp EXIT
        let mut c = vec![0xb8];
        c.extend_from_slice(&(k as u32).to_le_bytes());
        c.push(0xe9);
        c.extend_from_slice(&rel32(a + 10, p + EXIT));
        put(a, &c);
    }
    let j = SharedJit::new(Config {
        ind_probe: true,
        count_ind: true,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    let mut th = JitThread::new(j.clone());
    let jump = |th: &mut JitThread, target: u64| {
        let mut cpu = CpuState::new();
        cpu.rip = p + L;
        cpu.gpr[1] = target;
        // SAFETY: the code lies in our mapping; a bad target faults as the guest's.
        let e = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut cpu);
        (e, cpu.gpr[0] as u32)
    };
    for _ in 0..2 {
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(jump(&mut th, a), (Exit::Boundary(p + EXIT), k as u32));
        }
    }
    let h0 = hits();
    let e = jump(&mut th, 0).0;
    assert!(matches!(e, Exit::Fault(_)), "null: {e:?}");
    assert_eq!(hits(), h0, "a null target is no probe hit");
    replace_cache_now(&mut j.lock());
    for k in [0, 5] {
        for d in 1..8u64 {
            let e = jump(&mut th, t[k] | d << 48).0;
            assert!(matches!(e, Exit::Fault(_)), "target {k} | {d} << 48: {e:?}");
        }
    }
    assert_eq!(hits(), h0, "no stale-generation entry from the probe");
    // the targets themselves are found again once translated in the new cache
    for _ in 0..2 {
        for (k, &a) in t.iter().enumerate() {
            assert_eq!(jump(&mut th, a), (Exit::Boundary(p + EXIT), k as u32));
        }
    }
    assert!(hits() > h0, "the new blocks are found");
}
