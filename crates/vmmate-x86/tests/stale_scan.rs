//! `VMMATE_X86_STALE_SCAN` (`Config::stale_scan`, diagnostic): a live block whose
//! guest bytes changed with no write fault (smc tracking is off in this process, as for a page
//! whose write protection was lost) is found by the scan, logged once with the thread that last
//! dispatched into it, and counted; a block whose bytes did not change is not. Its own test
//! binary: smc stays off and the scan's counters are this test's alone.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{Config, JitThread, PUBLISH_HOOK, SharedJit, smc, stalescan};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit};

fn map() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            smc::page_size() as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `mov $v, %eax` then a 2-byte nop at `at`; the exit is at `at + 7`.
fn emit(at: u64, v: u32) {
    let mut b = vec![0xb8];
    b.extend_from_slice(&v.to_le_bytes());
    b.extend_from_slice(&[0x66, 0x90]);
    for (i, &c) in b.iter().enumerate() {
        // SAFETY: our own mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = [0u64; 32];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 24;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[reg::RAX]
}

/// The code `rewrite` changes while its block is being published (`PUBLISH_HOOK`).
static TARGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

extern "C" fn rewrite(rip: u64) {
    if rip == TARGET.load(Relaxed) {
        emit(rip, 9);
    }
}

/// (one test: the scan's counters are process-wide)
#[test]
fn the_scan_finds_a_live_block_whose_bytes_changed() {
    // without the switch nothing is kept, so nothing is compared
    let o = map();
    emit(o, 1);
    let j = SharedJit::new(Config::default());
    j.lock().add_exit(o + 7);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, o), 1);
    emit(o, 3);
    assert!(stalescan::scan(&j).is_empty());
    assert_eq!(stalescan::COMPARED.load(Relaxed), 0);
    assert_eq!(stalescan::FOUND.load(Relaxed), 0);

    let (m, n) = (map(), map());
    emit(m, 1);
    emit(n, 5);
    let j = SharedJit::new(Config {
        stale_scan: true,
        ..Config::default()
    });
    j.lock().add_exit(m + 7);
    j.lock().add_exit(n + 7);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, m), 1);
    assert_eq!(run(&mut th, n), 5);
    assert!(stalescan::scan(&j).is_empty(), "nothing changed yet");
    assert_eq!(stalescan::FOUND.load(Relaxed), 0);
    emit(m, 2);
    // (smc off: the old translation still runs)
    assert_eq!(run(&mut th, m), 1);
    let lines = stalescan::scan(&j);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("block {m:#x} "))
            && lines[0].contains(&format!("changed at {:#x}", m + 1)),
        "{}",
        lines[0]
    );
    assert!(!lines[0].contains("dispatched by []"), "{}", lines[0]);
    assert_eq!(stalescan::FOUND.load(Relaxed), 1);
    assert!(stalescan::scan(&j).is_empty(), "reported once");
    assert_eq!(stalescan::FOUND.load(Relaxed), 1);
    assert_eq!(stalescan::SCANS.load(Relaxed), 4);
    assert!(stalescan::COMPARED.load(Relaxed) >= 6);

    // changed between the translation and its publication: publish's own rehash translates it
    // again (SMC_RACES), so the published block is current and the scan reports nothing
    let p = map();
    emit(p, 7);
    TARGET.store(p, Relaxed);
    PUBLISH_HOOK.store(rewrite as extern "C" fn(u64) as usize, Relaxed);
    j.lock().add_exit(p + 7);
    let got = run(&mut th, p);
    PUBLISH_HOOK.store(0, Relaxed);
    assert_eq!(got, 9, "translated again from the new bytes");
    assert!(stalescan::scan(&j).is_empty());
    assert_eq!(stalescan::FOUND.load(Relaxed), 1);

    // a block of a retired cache is kept (no drop finds it): changed after the replacement, it
    // is reported as such; the current cache's new translation of the same code is not stale
    let q = map();
    emit(q, 4);
    j.lock().add_exit(q + 7);
    assert_eq!(run(&mut th, q), 4);
    vmmate_x86::jit::replace_cache_now(&mut j.lock());
    emit(q, 6);
    assert_eq!(run(&mut th, q), 6, "translated again in the new cache");
    let lines = stalescan::scan(&j);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("block {q:#x} ")) && lines[0].contains("in a retired cache"),
        "{}",
        lines[0]
    );
    assert_eq!(stalescan::REPLACED.load(Relaxed), 1);
    assert_eq!(stalescan::FOUND.load(Relaxed), 2);
    // nothing here ran retired code: the run after the replacement took the locked lookup
    for c in [
        &stalescan::RETIRED_TABLE,
        &stalescan::RETIRED_RING,
        &stalescan::RETIRED_HELD,
    ] {
        assert_eq!(c.load(Relaxed), 0);
    }
    assert_eq!(run(&mut th, q), 6);
    assert_eq!(stalescan::RETIRED_TABLE.load(Relaxed), 0);
    // the first stale block was the current cache's, the second a retired one's
    assert_eq!(stalescan::FOUND_CURRENT.load(Relaxed), 1);
    // no guest fault here
    assert_eq!(stalescan::NO_RIP.load(Relaxed), 0);
}
