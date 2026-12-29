//! TIER3 WP-E, option A (decided 18 Nov): with a tier-3 switch on, the persistent cache holds
//! canonical translations only, made and keyed with the tier-3 switches off. A warm start
//! loads them, hot ones (a back edge links to them) are translated again in their tier-3 form,
//! and live translations are never saved; a loaded block faulting mid-run reports the state a
//! fresh translation reports. "FUNC on" is stood in for by `unitrt::TEST_MARK` (every live
//! translation a unit; the cache's never). x86-64 only: i386's cache is off unless the ahead
//! worker is forced on (tc.rs mode_for), and the option-A code is the same for both.
//! Its own test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt::{self, Store};
use vmmate_x86::jit::{Config, SharedJit, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Fault};

const SIZE: u64 = 0x60000;

/// A fake PE32+ image at a fresh 64 KiB boundary (as tests/tc_rebase.rs), read-only.
fn image(code: &[(u64, &[u8])], stamp: u32) -> u64 {
    // SAFETY: a fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside the mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, (SIZE - 0x1000) as usize);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = stamp;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ) },
        0
    );
    base
}

fn rel(at: u64, len: u64, to: u64) -> [u8; 4] {
    (to.wrapping_sub(at + len) as u32).to_le_bytes()
}

/// The loop (rvas, each part more than 32 pages from the next, beyond threading's reach, so
/// each is a block of its own): P 0x1000: mov eax, 0; mov ecx, 50; jmp H (forward);
/// H 0x22000: add eax, 2; dec ecx; jmp Y (forward); Y 0x44000: test ecx, ecx; jnz H (a back
/// edge: a link); then the exit at 0x44008. eax = 100.
fn the_loop() -> Vec<(u64, Vec<u8>)> {
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&rel(0x100a, 5, 0x22000));
    let mut h = vec![0x83, 0xc0, 2, 0xff, 0xc9, 0xe9];
    h.extend_from_slice(&rel(0x22005, 5, 0x44000));
    let mut y = vec![0x85, 0xc9, 0x0f, 0x85];
    y.extend_from_slice(&rel(0x44002, 6, 0x22000));
    vec![(0x1000, p), (0x22000, h), (0x44000, y)]
}

/// The loop's code and more, as [`image`] takes it.
fn parts<'a>(l: &'a [(u64, Vec<u8>)], more: &[(u64, &'a [u8])]) -> Vec<(u64, &'a [u8])> {
    l.iter()
        .map(|(r, b)| (*r, b.as_slice()))
        .chain(more.iter().copied())
        .collect()
}

fn fresh(exits: &[u64]) -> (Arc<SharedJit>, Emulator) {
    fresh_with(exits, Config::default())
}

/// [`fresh`] with `cfg`: "FUNC on" runs set a real tier-3 switch (STATEMAP), so the cache
/// keys and the ahead worker's Config are the canonical ones only if `unitrt::canonical` makes
/// them so.
fn fresh_with(exits: &[u64], cfg: Config) -> (Arc<SharedJit>, Emulator) {
    vmmate_x86::jit::tc_test_reset();
    let j = SharedJit::new(cfg);
    let mut e = Emulator::with_shared(j.clone());
    for &x in exits {
        e.add_exit(x);
    }
    (j, e)
}

fn run(emu: &mut Emulator, rip: u64, stack: &mut [u64]) -> (Exit, CpuState) {
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    (e, cpu)
}

fn env(root: &std::path::Path, mode: &str) {
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", mode);
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", root);
    }
}

#[test]
fn warm_start_with_func_on_loads_canonical_blocks_and_tiers_up_hot_ones() {
    let root = std::env::temp_dir().join(format!("vmm-unitrt-warm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    env(&root, "1");
    smc::enable();
    vmmate_x86::jit::fault::install();
    vmmate_x86::jit::fault::install_guest_faults();
    let mut stack = vec![0u64; 512];
    let l = the_loop();
    // a load from a PROT_NONE page mid-block: mov eax, 7; mov rcx, guard; mov ecx, [rcx];
    // add eax, 1; then the exit at 0x2013
    // SAFETY: a fresh inaccessible mapping of our own.
    let guard = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    let mut faulting = vec![0xb8, 7, 0, 0, 0, 0x48, 0xb9];
    faulting.extend_from_slice(&guard.to_le_bytes());
    faulting.extend_from_slice(&[0x8b, 0x09, 0x83, 0xc0, 1]);
    let a = image(&parts(&l, &[(0x2000, &faulting)]), 0x5eed_0004);
    let exits = [a + 0x44008, a + 0x2013];

    // 1. FUNC off: everything saved (the canonical key is FUNC off's own)
    unitrt::TEST_MARK.store(0, Relaxed);
    let (_j, mut emu) = fresh(&exits);
    let (x, cpu) = run(&mut emu, a + 0x1000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(a + 0x44008), 100));
    let (fx, fcpu) = run(&mut emu, a + 0x2000, &mut stack);
    assert!(matches!(fx, Exit::Fault(Fault::PageFault)), "{fx:?}");
    assert_eq!(fcpu.rip, a + 0x200f, "the fault is the load's");
    vmmate_x86::jit::tc_finish();

    // 2. FUNC on: the canonical blocks load; the back edge Y -> H tiers H up (a unit now)
    unitrt::TEST_MARK.store(1, Relaxed);
    let (t0, u0) = (
        unitrt::TC_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
    );
    let (j, mut emu) = fresh_with(
        &exits,
        Config {
            statemap: true,
            ..Config::default()
        },
    );
    let (x, cpu) = run(&mut emu, a + 0x1000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(a + 0x44008), 100));
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert!(
        loaded & 0xffff_ffff >= 3,
        "P, H and Y load: {loaded:#x} {refused:?}"
    );
    assert_eq!(
        unitrt::TC_TIERUP.load(Relaxed) - t0,
        1,
        "the hot block tiered up, and only it"
    );
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
        "in its tier-3 form (a unit here)"
    );
    {
        let g = j.lock();
        let (unit, _, _) = unitrt::block_shape(&g, a + 0x22000).expect("H translated");
        assert!(unit, "H runs as a unit");
        for (r, n) in [(0x1000, "P"), (0x44000, "Y")] {
            let (unit, _, _) = unitrt::block_shape(&g, a + r).expect("translated");
            assert!(!unit, "{n} is no back edge's target: it stays canonical");
        }
    }
    // a loaded block faulting mid-run: the state a fresh translation reported
    let (gx, gcpu) = run(&mut emu, a + 0x2000, &mut stack);
    assert_eq!(gx, fx);
    assert_eq!(
        (gcpu.rip, gcpu.gpr, gcpu.fault_addr),
        (fcpu.rip, fcpu.gpr, fcpu.fault_addr),
        "the loaded block's fault state"
    );
    vmmate_x86::jit::tc_finish();

    // 3. a cold image with FUNC on: no live translation saved; FUNC off then loads nothing
    let b = image(&parts(&l, &[]), 0x5eed_0005);
    let bexits = [b + 0x44008];
    let n0 = unitrt::not_stored(Store::Tc);
    // (P stays a plain block: a live translation that is no unit is left out too)
    unitrt::TEST_MARK_SKIP.store(b + 0x1000, Relaxed);
    let (_j, mut emu) = fresh_with(
        &bexits,
        Config {
            statemap: true,
            ..Config::default()
        },
    );
    let (x, cpu) = run(&mut emu, b + 0x1000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(b + 0x44008), 100));
    assert!(
        unitrt::not_stored(Store::Tc) > n0,
        "live translations left out"
    );
    vmmate_x86::jit::tc_finish();
    unitrt::TEST_MARK.store(0, Relaxed);
    unitrt::TEST_MARK_SKIP.store(0, Relaxed);
    let before = vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff;
    let (_j, mut emu) = fresh(&bexits);
    let (x, _) = run(&mut emu, b + 0x1000, &mut stack);
    assert_eq!(x, Exit::Boundary(b + 0x44008));
    let after = vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff;
    assert_eq!(after, before, "nothing of image b was saved");
    let _ = std::fs::remove_dir_all(&root);
}
