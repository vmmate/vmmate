//! TIER3 WP-E (plan tier3-function-translation §3.3-E, §12 finding 5): the persistent cache saves
//! no unit (nor, with WP-A's records, a block with state records), and the other blocks of the
//! image save and load as before. The translator's units are stood in for by
//! `unitrt::TEST_MARK` (one entry marked). Its own test binary: the cache mode is process-wide
//! (`VMMATE_X86_TC`).

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt::{self, Store};
use vmmate_x86::jit::{Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SIZE: u64 = 0x20000;

/// A fake PE32+ image at a fresh 64 KiB boundary (as tests/tc_rebase.rs), read-only.
fn image(code: &[(u64, &[u8])]) -> u64 {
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
        std::ptr::write_bytes(p.add(0x1000), 0xcc, 0x8000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = 0x5eed_0003;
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

fn run(emu: &mut Emulator, rip: u64, exit: u64, stack: &mut [u64]) -> u64 {
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

fn fresh(exits: &[u64]) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    for &x in exits {
        e.add_exit(x);
    }
    e
}

#[test]
fn units_are_never_saved_and_the_other_blocks_load() {
    let root = std::env::temp_dir().join(format!("vmm-unitrt-tc-{}", std::process::id()));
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
    // 0x1000: mov eax, 7; add eax, 5 (exit 0x1008); 0x2000: mov eax, 3; add eax, 4 (exit 0x2008)
    let plain: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let unit: &[u8] = &[0xb8, 3, 0, 0, 0, 0x83, 0xc0, 4];
    let a = image(&[(0x1000, plain), (0x2000, unit)]);
    let exits = [a + 0x1008, a + 0x2008];
    let mut stack = vec![0u64; 512];

    unitrt::TEST_MARK.store(1, Relaxed);
    unitrt::TEST_MARK_RIP.store(a + 0x2000, Relaxed);
    let (u0, n0) = (
        unitrt::UNITS_PUBLISHED.load(Relaxed),
        unitrt::not_stored(Store::Tc),
    );
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, a + 0x1000, a + 0x1008, &mut stack), 12);
    assert_eq!(run(&mut emu, a + 0x2000, a + 0x2008, &mut stack), 7);
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
        1,
        "the marked entry is a unit"
    );
    assert_eq!(
        unitrt::not_stored(Store::Tc) - n0,
        1,
        "the unit is not recorded"
    );
    vmmate_x86::jit::tc_finish();

    // the next process (no units): the plain block loads, the unit's entry is translated
    unitrt::TEST_MARK.store(0, Relaxed);
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, a + 0x1000, a + 0x1008, &mut stack), 12);
    assert_eq!(run(&mut emu, a + 0x2000, a + 0x2008, &mut stack), 7);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(
        loaded & 0xffff_ffff,
        1,
        "only the plain block loads: {refused:?}"
    );
    assert_eq!(refused.iter().sum::<u64>(), 0, "{refused:?}");
    vmmate_x86::jit::tc_finish();

    // now the 0x2000 block was a block: saved, and both load
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, a + 0x1000, a + 0x1008, &mut stack), 12);
    assert_eq!(run(&mut emu, a + 0x2000, a + 0x2008, &mut stack), 7);
    let (loaded, _, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(
        loaded & 0xffff_ffff,
        1 + 2,
        "both load once the entry was a block"
    );
    let _ = std::fs::remove_dir_all(&root);
}
