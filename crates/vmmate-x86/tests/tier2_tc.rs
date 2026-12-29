//! Tier 2 and the persistent translated-code cache: a loaded block's slot back to a
//! loop head is not pre-linked while tier 2 is on, so its first exit asks Jit::t2_wants for the
//! loop, as a translated block's does. Pre-linked, a cached loop never tiered up: with a warm
//! cache 7z's benchmark ran with 0-2 regions against 23 with a cold one. Its own test binary:
//! the cache mode is process-wide (VMMATE_X86_TC).

use vmmate_x86::jit::{Config, fault, smc, tier2_stats};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A fake PE32+ image at a 64 KiB boundary (as tc_group.rs's): (base, size).
fn image(code: &[(u64, &[u8])]) -> (u64, u64) {
    const SIZE: u64 = 0x20000;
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
        std::ptr::write_bytes(p.add(0x1000), 0xcc, 0x4000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = 0x5eed_0002;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    (base, SIZE)
}

/// A new process, as far as the cache knows, with tier 2 on.
fn fresh(exit: u64) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(
        Mode::Jit,
        Config {
            tier2: 32,
            ..Config::default()
        },
    );
    e.add_exit(exit);
    e
}

/// From the head with ecx = 50 to the exit: rax back.
fn run(emu: &mut Emulator, head: u64, exit: u64, stack: &mut [u64]) -> u64 {
    let mut cpu = CpuState::new();
    cpu.rip = head;
    cpu.gpr[1] = 50;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

#[test]
fn a_cached_loop_still_tiers_up() {
    let root = std::env::temp_dir().join(format!("vmm-tct2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    fault::install_guest_faults();
    // 0xc000: add $1,%eax; dec %ecx; jne 0xd000 (0xc00b: the exit)
    // 0xd000: cmp $0,%ecx; jne 0xc000 (a slot back to the head, in a block of its own)
    let head: &[u8] = &[0x83, 0xc0, 0x01, 0xff, 0xc9, 0x0f, 0x85, 0xf5, 0x0f, 0, 0];
    let back: &[u8] = &[0x83, 0xf9, 0x00, 0x0f, 0x85, 0xf7, 0xef, 0xff, 0xff];
    let (base, size) = image(&[(0xc000, head), (0xd000, back)]);
    // SAFETY: our own mapping.
    let rc = unsafe { libc::mprotect(base as *mut libc::c_void, size as usize, libc::PROT_READ) };
    assert_eq!(rc, 0);
    let mut stack = vec![0u64; 512];
    let exit = base + 0xc00b;
    let mut emu = fresh(exit);
    assert_eq!(run(&mut emu, base + 0xc000, exit, &mut stack), 50);
    vmmate_x86::jit::tc_finish();
    // a new process: both blocks from the cache (the second as the first's successor)
    let mut emu = fresh(exit);
    let before = tier2_stats();
    assert_eq!(run(&mut emu, base + 0xc000, exit, &mut stack), 50);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded, 2, "refused {refused:?} (the blocks not cached)");
    let after = tier2_stats();
    assert_eq!(
        after.regions + after.refused - before.regions - before.refused,
        1,
        "the cached loop never asked tier 2: {:#?}",
        vmmate_x86::jit::tier2_log()
    );
    let _ = std::fs::remove_dir_all(&root);
}
