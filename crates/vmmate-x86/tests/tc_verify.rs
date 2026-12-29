//! The persistent translated-code cache's verify mode (x86-emulator.md 10.10, increment 2): a
//! saved block, rebuilt with this process's relocations, equals a fresh translation of it;
//! nothing is loaded. Its own test
//! binary: the cache mode is process-wide (`VMMATE_X86_TC`).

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
fn cached_blocks_equal_fresh_translations() {
    let root = std::env::temp_dir().join(format!("vmm-tcverify-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "verify");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    // cpuid (through the interpreter helper); mov eax, 7; add eax, 5; then the exit
    let code: &[u8] = &[0x0f, 0xa2, 0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let (base, size) = image(&[(0x1000, code)]);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let (b, x) = (base + 0x1000, base + 0x100a);
    let mut emu = fresh(&[x]);
    assert_eq!(run(&mut emu, b, x, &mut stack), 12);
    vmmate_x86::jit::tc_finish();
    let mut emu = fresh(&[x]);
    assert_eq!(run(&mut emu, b, x, &mut stack), 12);
    let (loaded, refused, compared, differ) = vmmate_x86::jit::tc_test_counts();
    assert_eq!((loaded, compared, differ), (0, 1, 0), "refused {refused:?}");
    let _ = std::fs::remove_dir_all(&root);
}
