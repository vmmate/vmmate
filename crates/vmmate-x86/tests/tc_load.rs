//! The persistent translated-code cache's loader (x86-emulator.md 10.10, increment 2): a block
//! saved by one translation cache is loaded by a fresh one (the in-memory state reset as in a
//! new process) and runs; a block whose guest bytes changed, a corrupted file and a symbolic
//! link are refused (translated instead). Its own test binary: the cache mode is process-wide
//! (`VMMATE_X86_TC`).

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

/// The extent (offset in the file, length) of block `rva`'s tag and record in a format-7 file.
fn record_at(d: &[u8], rva: u32) -> (usize, usize) {
    let le = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize;
    let n = le(56);
    let blob = 128 + 12 * n;
    (0..n)
        .map(|k| 128 + 12 * k)
        .find(|&e| le(e) == rva as usize)
        .map(|e| (blob + le(e + 4), le(e + 8)))
        .expect("the block's entry")
}

fn write_code(at: u64, bytes: &[u8]) {
    let page = at & !0x3fff;
    protect(page, 0x4000, libc::PROT_READ | libc::PROT_WRITE);
    // SAFETY: our own image page, writable for the moment.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    protect(page, 0x4000, libc::PROT_READ);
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
fn saved_blocks_load_and_changed_ones_do_not() {
    let root = std::env::temp_dir().join(format!("vmm-tcload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        // (no successors loaded with a block: the link path is tested here, groups in
        // tc_group.rs)
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    // (a fault in a fault-safe copy ends the copy: cache files are mapped)
    vmmate_x86::jit::fault::install();
    // mov eax, 7; add eax, 5 (then the exit), in three places; the first one after a cpuid
    // (an interpreter-helper instruction: a relocated helper instruction in the cached block)
    let code: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let first: &[u8] = &[0x0f, 0xa2, 0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    // and a pair linked by a taken conditional jump: mov eax, 7; cmp eax, 7; je +0xfe4 (to
    // 0xd000), its fall-through an exit; at 0xd000: add eax, 5, then an exit
    let pair: &[u8] = &[
        0xb8, 7, 0, 0, 0, 0x83, 0xf8, 7, 0x0f, 0x84, 0xe4, 0x0f, 0, 0,
    ];
    let (base, size) = image(&[
        (0x1000, first),
        (0x5000, code),
        (0x9000, code),
        (0xc00e, pair),
        (0xd000, &[0x83, 0xc0, 5]),
    ]);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let blocks = [base + 0x1000, base + 0x5000, base + 0x9000];
    let ends = [base + 0x100a, base + 0x5008, base + 0x9008];
    let exits = [ends[0], ends[1], ends[2], base + 0xc01c, base + 0xd003];
    let mut emu = fresh(&exits);
    for (&b, &e) in blocks.iter().zip(&ends) {
        assert_eq!(run(&mut emu, b, e, &mut stack), 12);
    }
    assert_eq!(run(&mut emu, base + 0xc00e, base + 0xd003, &mut stack), 12);
    vmmate_x86::jit::tc_finish();
    assert_eq!(
        vmmate_x86::jit::tc_test_counts().0,
        0,
        "nothing to load at first"
    );

    // a new process: the first block loads and runs
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[0], ends[0], &mut stack), 12);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded, 1, "refused: {refused:?}");
    // the linked pair: the first one at the miss, the second one at the link (under the lock)
    assert_eq!(run(&mut emu, base + 0xc00e, base + 0xd003, &mut stack), 12);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    // (the upper half counts the loads made at a link)
    assert_eq!(loaded, 1 << 32 | 3, "refused: {refused:?}");

    // the second block's code changed (add eax, 6): refused for its bytes, translated
    write_code(blocks[1] + 7, &[6]);
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[1], ends[1], &mut stack), 13);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    let loaded = loaded & 0xffff_ffff;
    assert_eq!(loaded, 3);
    assert_eq!(refused[3], 1, "refused for its bytes: {refused:?}");

    // (format 7: the file was mapped, not read into memory)
    let (opened, mapped, _) = vmmate_x86::jit::tc_test_files();
    assert!(opened >= 2 && mapped == opened, "{opened} {mapped}");

    // a bit flipped in the third block's record: that record fails its tag, the block is
    // translated
    let dirs = key_dirs(&root);
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let dir = &dirs[0];
    let file = dir.join(vmmate_x86::jit::tc_test_file_name(base).expect("image"));
    let good = std::fs::read(&file).unwrap();
    let (at, len) = record_at(&good, 0x9000);
    let mut bad = good.clone();
    bad[at + len - 3] ^= 1;
    std::fs::write(&file, &bad).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[2], ends[2], &mut stack), 12);
    let c = vmmate_x86::jit::tc_test_counts();
    assert_eq!(c.0 & 0xffff_ffff, 3);
    assert_eq!(c.1[6], 1, "refused as a record: {c:?}");
    assert_eq!(vmmate_x86::jit::tc_test_files().2, 1, "one tag refused");
    // ... recorded again, and the exit's write puts the new record in the damaged one's
    // place: it loads in the next process
    vmmate_x86::jit::tc_finish();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[2], ends[2], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 4);
    assert_eq!(
        vmmate_x86::jit::tc_test_files().2,
        1,
        "no tag refused since"
    );
    // ... and the others in the damaged file still loaded (here: the first one)
    std::fs::write(&file, &bad).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[0], ends[0], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 5);
    // the header's tag damaged: the file is not used at all
    let mut bad = good.clone();
    bad[100] ^= 1;
    std::fs::write(&file, &bad).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[0], ends[0], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 5);

    // a symbolic link in its place (to an intact copy): not followed
    let copy = root.join("copy.tc");
    std::fs::write(&copy, &good).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&copy, &file).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[2], ends[2], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 5);

    // the intact file back: the third block loads
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, &good).unwrap();
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, blocks[2], ends[2], &mut stack), 12);
    let c = vmmate_x86::jit::tc_test_counts();
    assert_eq!(c.0 & 0xffff_ffff, 6, "{c:?}");
    // ... but not with another exit registered in its image (the digest differs)
    let mut emu = fresh(&[
        exits[0],
        exits[1],
        exits[2],
        exits[3],
        exits[4],
        base + 0x9004,
    ]);
    assert_eq!(run(&mut emu, blocks[2], ends[2], &mut stack), 12);
    let c = vmmate_x86::jit::tc_test_counts();
    assert_eq!((c.0 & 0xffff_ffff, c.1[4]), (6, 1), "{c:?}");
    let _ = std::fs::remove_dir_all(&root);
}
