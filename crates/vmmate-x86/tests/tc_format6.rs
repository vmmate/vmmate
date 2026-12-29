//! The persistent translated-code cache's fallback format (x86-emulator.md 10.32):
//! `VMMATE_X86_TC_FORMAT=6` writes and reads the format read whole into memory and
//! authenticated as a whole (10.16), in a directory of its own (the codegen key covers the
//! format): a block saved by one translation cache loads in a fresh one, nothing is mapped, and
//! a damaged file is not read at all. Its own test binary: the format is process-wide.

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

/// A new process, as far as the cache knows.
fn fresh(exits: &[u64]) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    for &x in exits {
        e.add_exit(x);
    }
    e
}

/// Codegen-key subdirectories under `root` (32 hex digits), excluding siblings like `hot/`.
fn key_dirs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_dir())
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .map(|e| e.path())
        .collect()
}

#[test]
fn format_6_saves_and_loads_whole_files() {
    let root = std::env::temp_dir().join(format!("vmm-tcf6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_FORMAT", "6");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    // (mapping would be possible: format 6 still reads whole files)
    vmmate_x86::jit::fault::install();
    // mov eax, 7; add eax, 5 (then the exit), twice
    let code: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let (base, size) = image(&[(0x1000, code), (0x5000, code)]);
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, size as usize, libc::PROT_READ) },
        0
    );
    let mut stack = vec![0u64; 512];
    let exits = [base + 0x1008, base + 0x5008];
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x1000, exits[0], &mut stack), 12);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    vmmate_x86::jit::tc_finish();
    let dirs = key_dirs(&root);
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let dir = &dirs[0];
    let file = dir.join(vmmate_x86::jit::tc_test_file_name(base).expect("image"));
    let good = std::fs::read(&file).unwrap();
    assert_eq!(&good[..8], b"VMMXTC\0\x01");
    assert_eq!(u32::from_le_bytes(good[8..12].try_into().unwrap()), 6);
    assert_eq!(u32::from_le_bytes(good[56..60].try_into().unwrap()), 2);

    // a new process loads from it; nothing is opened as format 7
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x1000, exits[0], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);
    assert_eq!(vmmate_x86::jit::tc_test_files(), (0, 0, 0));

    // one bit of the last record flipped: the whole file is refused (the MAC over all of it)
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 40] ^= 1;
    std::fs::write(&file, &bad).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x1000, exits[0], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);
    let _ = std::fs::remove_dir_all(&root);
}
