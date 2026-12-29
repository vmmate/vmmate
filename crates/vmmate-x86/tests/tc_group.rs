//! The persistent translated-code cache's group loads (x86-emulator.md 10.10, increments 2
//! and 3): a block loaded at a miss brings its direct successors from the same file, and their
//! slots are patched to each other (pre-links) so the pair runs without a link request. Its own
//! test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use vmmate_x86::jit::{Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A fake PE32+ image at a 64 KiB boundary: (base, size).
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
        *(pe.add(8) as *mut u32) = 0x5eed_0001;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    (base, SIZE)
}

fn protect(a: u64, len: u64, prot: i32) {
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(a as *mut libc::c_void, len as usize, prot) },
        0
    );
}

/// Run from `rip` to the exit at `exit` (rax back).
fn run(emu: &mut Emulator, rip: u64, exit: u64, stack: &mut [u64]) -> u64 {
    emu.add_exit(exit);
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

/// A new process, as far as the cache knows: a fresh translation cache, nothing in memory,
/// with the image's exits registered (they are part of the image's digest: the same set as
/// when the blocks were saved).
fn fresh(exits: &[u64]) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    for &x in exits {
        e.add_exit(x);
    }
    e
}

#[test]
fn successors_load_with_a_block_and_are_prelinked() {
    let root = std::env::temp_dir().join(format!("vmm-tcgroup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    // mov eax, 7; cmp eax, 7; je +0xfe4 (to 0xd000), its fall-through an exit; at 0xd000:
    // add eax, 5, then an exit
    let pair: &[u8] = &[
        0xb8, 7, 0, 0, 0, 0x83, 0xf8, 7, 0x0f, 0x84, 0xe4, 0x0f, 0, 0,
    ];
    let (base, size) = image(&[(0xc00e, pair), (0xd000, &[0x83, 0xc0, 5])]);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let exits = [base + 0xc01c, base + 0xd003];
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0xc00e, base + 0xd003, &mut stack), 12);
    vmmate_x86::jit::tc_finish();
    // a new process: the first block at the miss, the second with it, linked at load
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0xc00e, base + 0xd003, &mut stack), 12);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded, 2, "refused {refused:?} (no load at a link)");
    let (group, prelinks) = vmmate_x86::jit::tc_test_group();
    assert_eq!((group, prelinks), (1, 1));
    // and it runs again through the pre-link
    assert_eq!(run(&mut emu, base + 0xc00e, base + 0xd003, &mut stack), 12);
    let _ = std::fs::remove_dir_all(&root);
}
