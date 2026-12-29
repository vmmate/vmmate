//! TIER3 hot-entry units with the persistent cache (x64's engine setup): a
//! cache-loaded canonical block tiers up into a unit at its back edge (counted as `tc_tierup`),
//! and in an image the cache has nothing of, a miss stays a canonical block until its back edge
//! tiers it up (`hot_tierup`).
//! Its own test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt;
use vmmate_x86::jit::{Config, SharedJit, UNIT_CAP_DEFAULT, smc};
use vmmate_x86::{CpuState, Emulator, Exit};

const SIZE: u64 = 0x30000;
const EXIT: u64 = 0x2200f;

/// A fake PE32+ image at a fresh 64 KiB boundary (as tests/unit_rt_form.rs), read-only.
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

/// A translator with the persistent cache; UNIT on with hot-entry units when `units`.
fn fresh(base: u64, units: bool) -> (Arc<SharedJit>, Emulator) {
    vmmate_x86::jit::tc_test_reset();
    let j = SharedJit::new(Config {
        unit_cap: if units { UNIT_CAP_DEFAULT } else { 0 },
        ..Config::default()
    });
    j.lock().set_unit_hot(units);
    let mut e = Emulator::with_shared(j.clone());
    e.add_exit(base + EXIT);
    (j, e)
}

fn run(emu: &mut Emulator, base: u64) -> u64 {
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = base + 0x1000;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(base + EXIT));
    cpu.gpr[0]
}

fn shape(j: &Arc<SharedJit>, rip: u64) -> (bool, bool) {
    let (unit, _, loops) = unitrt::block_shape(&j.lock(), rip).expect("translated");
    (unit, loops)
}

fn counts() -> (u64, u64) {
    (
        unitrt::TC_TIERUP.load(Relaxed),
        unitrt::HOT_TIERUP.load(Relaxed),
    )
}

/// P 0x1000: mov eax, 0; mov ecx, 50; jmp H. H 0x22000: add eax, 2; test cl, 1; jz 1f;
/// add eax, 1; 1: dec ecx; jnz H; then the exit at 0x2200f. eax = 125.
#[test]
fn cached_and_missed_blocks_tier_up_at_their_back_edge() {
    let root = std::env::temp_dir().join(format!("vmm-unithot-warm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "4071".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    vmmate_x86::jit::fault::install();
    vmmate_x86::jit::fault::install_guest_faults();
    let mut p = vec![0xb8, 0, 0, 0, 0, 0xb9, 50, 0, 0, 0, 0xe9];
    p.extend_from_slice(&(0x22000u32 - 0x100f).to_le_bytes());
    let h = [
        0x83, 0xc0, 2, 0xf6, 0xc1, 1, 0x74, 3, 0x83, 0xc0, 1, 0xff, 0xc9, 0x75, 0xf1,
    ];
    let parts: [(u64, &[u8]); 2] = [(0x1000, &p), (0x22000, &h)];

    // 1. UNIT off: the canonical blocks are saved
    let a = image(&parts, 0x4071_0001);
    let (_j, mut emu) = fresh(a, false);
    assert_eq!(run(&mut emu, a), 125);
    vmmate_x86::jit::tc_finish();

    // 2. warm: P and H load, H's back edge tiers the cached block up (tc_tierup)
    let (tc0, hot0) = counts();
    let (j, mut emu) = fresh(a, true);
    assert_eq!(run(&mut emu, a), 125);
    let (tc, hot) = counts();
    assert!(tc > tc0, "the cached H tiered up");
    assert_eq!(
        hot, hot0,
        "no miss tiered up: both blocks came from the cache"
    );
    assert_eq!(
        shape(&j, a + 0x22000),
        (true, true),
        "H is a unit with its loop"
    );
    assert!(
        !shape(&j, a + 0x1000).0,
        "P stays the cached canonical block"
    );
    vmmate_x86::jit::tc_finish();

    // 3. an image the cache has nothing of: P and H miss into canonical blocks, H's back edge
    // tiers it up (hot_tierup)
    let b = image(&parts, 0x4071_0002);
    let (tc0, hot0) = counts();
    let (j, mut emu) = fresh(b, true);
    assert_eq!(run(&mut emu, b), 125);
    let (tc, hot) = counts();
    assert_eq!(tc, tc0, "nothing came from the cache");
    assert!(hot > hot0, "the missed H tiered up");
    assert_eq!(
        shape(&j, b + 0x22000),
        (true, true),
        "H is a unit with its loop"
    );
    assert!(
        !shape(&j, b + 0x1000).0,
        "P, no back edge's target, stays a block"
    );
    vmmate_x86::jit::tc_finish();
    let _ = std::fs::remove_dir_all(&root);
}
