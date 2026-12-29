//! Checkpoints leave small deltas to big cache files for later (x86-emulator.md 10.35). A
//! deferred block is written by a later checkpoint once it has waited its time, once the
//! process's deferred bytes reach their bound, when the recording cap is near (`full`), and at
//! exit. Its own test binary: the cache mode is process-wide. Checkpoints are run by hand
//! (`VMMATE_X86_TC_CHECKPOINT_S=0`: no checkpoint thread).

use vmmate_x86::jit::{self, Config, smc};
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

/// Blocks in a format-7 file: the header's index plus every appended segment's (hygiene-3,
/// New blocks for an existing file go into a segment after its valid end, the
/// header's count stays). Segment tags are not verified here; the emulator's own tests do that.
fn index_len(path: &std::path::Path) -> u32 {
    let d = std::fs::read(path).unwrap();
    assert_eq!(&d[..8], b"VMMXTC\0\x01");
    let le32 = |at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap());
    let le64 = |at: usize| u64::from_le_bytes(d[at..at + 8].try_into().unwrap()) as usize;
    let mut n = le32(56);
    let mut pos = le64(80) + le64(88); // blob offset + length: the header's valid end
    while pos + 64 <= d.len() && &d[pos..pos + 8] == b"VMMXTCS7" {
        let k = le32(pos + 16);
        n += k;
        pos += 64 + 12 * k as usize + le64(pos + 24);
    }
    n
}

fn tc_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(dirs) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    dirs.flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tc"))
        .collect()
}

#[test]
fn deferred_blocks_are_written_later() {
    let root = std::env::temp_dir().join(format!("vmm-tcdefer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "save");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
    }
    // every file counts as big, every delta as small; no byte or age bound reached
    jit::tc_test_defer_params(0, 0, 1 << 30, 3600);
    smc::enable();
    let code: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let rvas = [0x1000u64, 0x1100, 0x1200, 0x1300, 0x1400, 0x1500];
    let blocks: Vec<(u64, &[u8])> = rvas.iter().map(|&r| (r, code)).collect();
    let (base, size) = image(&blocks);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    let mut run_at = |emu: &mut Emulator, rva: u64| {
        assert_eq!(run(emu, base + rva, base + rva + 8, &mut stack), 12);
    };
    let done = |wrote, left| jit::TcCkpt::Done { wrote, left };
    // no file yet: written at once
    run_at(&mut emu, 0x1000);
    assert_eq!(jit::tc_test_checkpoint(false), done(true, 0));
    let files = tc_files(&root);
    assert_eq!(files.len(), 1);
    assert_eq!(index_len(&files[0]), 1);
    // a small delta to a (now big) file: left for later
    run_at(&mut emu, 0x1100);
    assert_eq!(jit::tc_test_checkpoint(false), done(false, 1));
    assert_eq!(index_len(&files[0]), 1);
    // the recording cap near: everything goes, the deferred block with it
    run_at(&mut emu, 0x1200);
    assert_eq!(jit::tc_test_checkpoint(true), done(true, 0));
    assert_eq!(index_len(&files[0]), 3);
    // waited its time: written
    run_at(&mut emu, 0x1300);
    assert_eq!(jit::tc_test_checkpoint(false), done(false, 1));
    jit::tc_test_defer_params(0, 0, 1 << 30, 0);
    assert_eq!(jit::tc_test_checkpoint(false), done(true, 0));
    assert_eq!(index_len(&files[0]), 4);
    // the process's bound reached: written
    jit::tc_test_defer_params(0, 0, 0, 3600);
    run_at(&mut emu, 0x1400);
    assert_eq!(jit::tc_test_checkpoint(false), done(true, 0));
    assert_eq!(index_len(&files[0]), 5);
    // left for later, then the exit writes it
    jit::tc_test_defer_params(0, 0, 1 << 30, 3600);
    run_at(&mut emu, 0x1500);
    assert_eq!(jit::tc_test_checkpoint(false), done(false, 1));
    assert_eq!(index_len(&files[0]), 5);
    jit::tc_finish();
    assert_eq!(index_len(&files[0]), 6);
    let _ = std::fs::remove_dir_all(&root);
}
