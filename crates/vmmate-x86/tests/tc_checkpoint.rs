//! The persistent translated-code cache's checkpoints (x86-emulator.md 10.14): blocks recorded
//! so far are written once recording pauses for `VMMATE_X86_TC_CHECKPOINT_S`, before any exit
//! (a killed process keeps them); the exit then writes only what came later. Its own test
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
fn checkpoint_writes_before_exit() {
    let root = std::env::temp_dir().join(format!("vmm-tcckpt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "save");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "1");
    }
    smc::enable();
    // two blocks: mov eax, 7; add eax, 5 at rva 0x1000 and 0x1100
    let code: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let (base, size) = image(&[(0x1000, code), (0x1100, code)]);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    assert_eq!(run(&mut emu, base + 0x1000, base + 0x1008, &mut stack), 12);
    assert!(
        tc_files(&root).is_empty(),
        "nothing written while recording"
    );
    // recording pauses: a checkpoint writes the block (1 s idle, checked every second)
    let t0 = std::time::Instant::now();
    while tc_files(&root).is_empty() && t0.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let files = tc_files(&root);
    assert_eq!(files.len(), 1, "a checkpoint wrote the image's file");
    assert_eq!(index_len(&files[0]), 1);
    // a later block: the exit adds it to the same file; the first is not recorded again
    assert_eq!(run(&mut emu, base + 0x1100, base + 0x1108, &mut stack), 12);
    vmmate_x86::jit::tc_finish();
    assert_eq!(index_len(&files[0]), 2);
    let _ = std::fs::remove_dir_all(&root);
}
