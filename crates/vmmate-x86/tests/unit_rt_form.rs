//! TIER3 WP-D with WP-E's runtime (option A): units really form (`unitrt::UNITS_FORM`), so UNIT
//! on alone is a tier-3 switch. A warm start loads the canonical blocks a UNIT-off run saved and
//! tiers the hot loop up into a unit translated by translate/unit.rs (no `unitrt::TEST_MARK`
//! stand-in); a cold run with UNIT on forms the unit live and saves none of its translations.
//! x86-64 (i386's cache is off unless the ahead worker is forced on, tc.rs mode_for).
//! Its own test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt::{self, Store};
use vmmate_x86::jit::{Config, SharedJit, UNIT_CAP_DEFAULT, smc};
use vmmate_x86::{CpuState, Emulator, Exit};

const SIZE: u64 = 0x30000;

/// A fake PE32+ image at a fresh 64 KiB boundary (as tests/unit_rt_warm.rs), read-only.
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

/// P 0x1000: mov eax, 0; mov ecx, 50; jmp H (more than 32 pages on: a block of its own). H
/// 0x22000, a loop with a join: add eax, 2; test cl, 1; jz 1f; add eax, 1; 1: dec ecx; jnz H;
/// then the exit at 0x2200f. eax = 100 + 25.
fn the_loop() -> [(u64, Vec<u8>); 2] {
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = vec![
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    [(0x1000, p), (0x22000, h)]
}

const EXIT: u64 = 0x2200f;
const EAX: u64 = 125;

fn unit_on() -> Config {
    Config {
        unit_cap: UNIT_CAP_DEFAULT,
        ..Config::default()
    }
}

fn fresh(base: u64, cfg: Config) -> (Arc<SharedJit>, Emulator) {
    vmmate_x86::jit::tc_test_reset();
    let j = SharedJit::new(cfg);
    let mut e = Emulator::with_shared(j.clone());
    e.add_exit(base + EXIT);
    (j, e)
}

fn run(emu: &mut Emulator, base: u64, stack: &mut [u64]) -> u64 {
    let mut cpu = CpuState::new();
    cpu.rip = base + 0x1000;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(base + EXIT));
    cpu.gpr[0]
}

fn loaded() -> u64 {
    vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff
}

#[test]
fn unit_on_forms_units_and_the_cache_keeps_canonical_blocks() {
    let root = std::env::temp_dir().join(format!("vmm-unitrt-form-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    vmmate_x86::jit::fault::install();
    vmmate_x86::jit::fault::install_guest_faults();
    let mut stack = vec![0u64; 512];
    let l = the_loop();
    let parts: Vec<(u64, &[u8])> = l.iter().map(|(r, b)| (*r, b.as_slice())).collect();

    // 1. UNIT off: the canonical blocks are saved
    let a = image(&parts, 0x5eed_0006);
    let (_j, mut emu) = fresh(a, Config::default());
    assert_eq!(run(&mut emu, a, &mut stack), EAX);
    vmmate_x86::jit::tc_finish();

    // 2. UNIT on: they load, and the back edge to H tiers H up into a unit formed by WP-D
    let (t0, u0) = (
        unitrt::TC_TIERUP.load(Relaxed),
        unitrt::UNITS_PUBLISHED.load(Relaxed),
    );
    let (j, mut emu) = fresh(a, unit_on());
    assert_eq!(run(&mut emu, a, &mut stack), EAX);
    let (n, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert!(n & 0xffff_ffff >= 2, "P and H load: {n:#x} {refused:?}");
    assert!(
        unitrt::TC_TIERUP.load(Relaxed) > t0,
        "the hot block tiered up"
    );
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
        "into a unit (formed, not marked)"
    );
    {
        let g = j.lock();
        let (unit, (lo, end), loops) = unitrt::block_shape(&g, a + 0x22000).expect("H");
        assert!(unit && loops, "H runs as a unit with its loop");
        assert!(
            lo <= a + 0x22000 && end >= a + EXIT,
            "its span: {lo:#x}..{end:#x}"
        );
        let (unit, _, _) = unitrt::block_shape(&g, a + 0x1000).expect("P");
        assert!(!unit, "P is no back edge's target: it stays canonical");
    }
    vmmate_x86::jit::tc_finish();

    // 3. a cold image with UNIT on: the unit forms live and nothing of it is saved
    let b = image(&parts, 0x5eed_0007);
    let (u0, n0) = (
        unitrt::UNITS_PUBLISHED.load(Relaxed),
        unitrt::not_stored(Store::Tc),
    );
    let (_j, mut emu) = fresh(b, unit_on());
    assert_eq!(run(&mut emu, b, &mut stack), EAX);
    assert!(unitrt::UNITS_PUBLISHED.load(Relaxed) > u0, "a unit formed");
    assert!(
        unitrt::not_stored(Store::Tc) > n0,
        "live translations left out"
    );
    vmmate_x86::jit::tc_finish();
    let before = loaded();
    let (_j, mut emu) = fresh(b, Config::default());
    assert_eq!(run(&mut emu, b, &mut stack), EAX);
    assert_eq!(loaded(), before, "nothing of image b was saved");
    let _ = std::fs::remove_dir_all(&root);
}
