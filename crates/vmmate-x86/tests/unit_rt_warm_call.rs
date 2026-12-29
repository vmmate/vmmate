//! TIER3 WP-E, option A: a call to a callee at a lower address than its
//! caller is no back edge. On a warm start with a tier-3 switch on, the call slot's first link
//! loads the callee's canonical block from the persistent cache (no tier-up, no live
//! translation), as a forward call does. "FUNC on" is stood in for by `unitrt::TEST_MARK` (every
//! live translation a unit; the cache's never). Its own test binary: the cache mode is
//! process-wide (`VMMATE_X86_TC`).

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

/// F 0x1000: add eax, 5; ret. P 0x22000 (more than 32 pages above F, beyond threading's reach):
/// mov eax, 0; call F; add eax, 1; then the exit at 0x2200d. eax = 6.
fn caller_above_callee() -> Vec<(u64, Vec<u8>)> {
    let f = vec![0x83, 0xc0, 5, 0xc3];
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xe8];
    p.extend_from_slice(&rel(0x22005, 5, 0x1000));
    p.extend_from_slice(&[0x83, 0xc0, 1]);
    vec![(0x1000, f), (0x22000, p)]
}

#[test]
fn warm_start_loads_a_callee_below_its_caller_canonical() {
    let root = std::env::temp_dir().join(format!("vmm-unitrt-call-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    env(&root, "1");
    smc::enable();
    vmmate_x86::jit::fault::install();
    let mut stack = vec![0u64; 512];
    let code = caller_above_callee();
    let parts: Vec<(u64, &[u8])> = code.iter().map(|(r, b)| (*r, b.as_slice())).collect();
    let a = image(&parts, 0x5eed_0006);
    let exits = [a + 0x2200d];

    // 1. FUNC off: every block saved
    unitrt::TEST_MARK.store(0, Relaxed);
    let (_j, mut emu) = fresh(&exits);
    let (x, cpu) = run(&mut emu, a + 0x22000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(a + 0x2200d), 6));
    vmmate_x86::jit::tc_finish();

    // 2. FUNC on: the call's first link loads F canonical, as for a forward call
    unitrt::TEST_MARK.store(1, Relaxed);
    let t0 = unitrt::TC_TIERUP.load(Relaxed);
    let (j, mut emu) = fresh_with(
        &exits,
        Config {
            statemap: true,
            ..Config::default()
        },
    );
    let (x, cpu) = run(&mut emu, a + 0x22000, &mut stack);
    assert_eq!((x, cpu.gpr[0]), (Exit::Boundary(a + 0x2200d), 6));
    assert_eq!(
        unitrt::TC_TIERUP.load(Relaxed) - t0,
        0,
        "a call to a lower address is no back edge: nothing tiers up"
    );
    {
        let g = j.lock();
        let (unit, _, _) = unitrt::block_shape(&g, a + 0x1000).expect("F translated");
        assert!(
            !unit,
            "F was loaded canonical from the cache, not translated live"
        );
    }
    vmmate_x86::jit::tc_finish();
    unitrt::TEST_MARK.store(0, Relaxed);
    let _ = std::fs::remove_dir_all(&root);
}
