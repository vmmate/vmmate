//! TIER3 WP-E, option A: the persistent cache's verify mode stays clean with a tier-3 switch on.
//! The cache holds canonical translations (saved here with FUNC off, whose key is the canonical
//! one), and the compare is with a canonical translation, not the live tier-3 one. "FUNC on" is
//! stood in for by `unitrt::TEST_MARK`. x86-64 only (i386's cache is off by default).
//! Its own test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt;
use vmmate_x86::jit::{Config, SharedJit, smc};
use vmmate_x86::{CpuState, Emulator, Exit};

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
    vmmate_x86::jit::tc_test_reset();
    let j = SharedJit::new(Config::default());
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
fn verify_mode_compares_canonical_translations_with_func_on() {
    let root = std::env::temp_dir().join(format!("vmm-unitrt-verify-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    env(&root, "verify");
    smc::enable();
    let mut stack = vec![0u64; 512];
    let l = the_loop();
    let a = image(&parts(&l, &[]), 0x5eed_0006);
    let exits = [a + 0x44008];
    unitrt::TEST_MARK.store(0, Relaxed);
    let (_j, mut emu) = fresh(&exits);
    assert_eq!(run(&mut emu, a + 0x1000, &mut stack).1.gpr[0], 100);
    vmmate_x86::jit::tc_finish();
    unitrt::TEST_MARK.store(1, Relaxed);
    let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    let (_j, mut emu) = fresh(&exits);
    let (x, cpu) = run(&mut emu, a + 0x1000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(a + 0x44008), 100));
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
        "the live translations are units"
    );
    let (loaded, refused, compared, differ) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded, 0, "verify mode loads nothing");
    assert!(compared >= 3, "P, H and Y compared: {compared} {refused:?}");
    assert_eq!(differ, 0, "canonical translations equal the cache's");
    let _ = std::fs::remove_dir_all(&root);
}
