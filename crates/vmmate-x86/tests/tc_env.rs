//! The persistent translated-code cache per environment (x86-emulator.md 10.13): with no test
//! root set it lives in `$WINEPREFIX/.vmmate-x86tc`; writing a file enforces the cap (the
//! least recently used files go, stale temporaries too); a file with group or other access, a
//! truncated or garbage file and a root that is a symbolic link are misses (translated,
//! correct). Its own test binary: the cache mode and root are process-wide.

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
fn the_cache_lives_in_the_prefix_and_bad_files_are_misses() {
    let tmp = std::env::temp_dir().join(format!("vmm-tcenv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let prefix = tmp.join("pfx");
    std::fs::create_dir_all(&prefix).unwrap();
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::remove_var("VMMATE_X86_TC_DIR");
        std::env::set_var("WINEPREFIX", &prefix);
        std::env::set_var("VMMATE_X86_TC_CAP_MIB", "1");
    }
    let root = prefix.join(".vmmate-x86tc");
    // an old codegen key's 2 MiB file, used long ago, and a dead writer's temporary: the cap
    // (1 MiB) evicts the first when this process writes, and the temporary goes too
    let old = root.join("00000000000000000000000000000000");
    std::fs::create_dir_all(&old).unwrap();
    for d in [&root, &old] {
        std::fs::set_permissions(d, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    }
    let old_file = old.join("old.tc");
    std::fs::write(&old_file, vec![0u8; 2 << 20]).unwrap();
    std::fs::set_permissions(
        &old_file,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old_file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    // (macOS never hands out pid 99999: PID_MAX, pids wrap below it)
    let dead = 99999;
    let stale = old.join(format!("old.tc.{dead}.0.tmp"));
    std::fs::write(&stale, b"x").unwrap();

    smc::enable();
    let code: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    let (base, size) = image(&[(0x1000, code), (0x5000, code)]);
    protect(base, size, libc::PROT_READ);
    let mut stack = vec![0u64; 512];
    let exits = [base + 0x1008, base + 0x5008];
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x1000, exits[0], &mut stack), 12);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    vmmate_x86::jit::tc_finish();

    // saved inside the prefix, under the codegen key's directory; the old key's file and the
    // temporary are gone (its directory, emptied just now, stays a day)
    let dirs: Vec<_> = key_dirs(&root).into_iter().filter(|p| *p != old).collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let file = dirs[0].join(vmmate_x86::jit::tc_test_file_name(base).expect("image"));
    assert!(file.is_file());
    assert!(!old_file.exists() && !stale.exists());
    assert_eq!(std::fs::read_dir(&old).unwrap().count(), 0);

    // a new process loads it
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x1000, exits[0], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);

    let good = std::fs::read(&file).unwrap();
    let mode = |m| {
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap()
    };
    // readable by the group or others: refused, translated, the right result
    mode(0o644);
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);
    mode(0o600);
    // truncated anywhere: a miss (and no crash)
    for n in [0, 1, 64, 127, 128, good.len() / 2, good.len() - 1] {
        std::fs::write(&file, &good[..n]).unwrap();
        let mut emu = fresh(&exits);
        assert_eq!(
            run(&mut emu, base + 0x5000, exits[1], &mut stack),
            12,
            "len {n}"
        );
        assert_eq!(
            vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff,
            1,
            "len {n}"
        );
    }
    // garbage of the right length: a miss
    std::fs::write(&file, vec![0x5a; good.len()]).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);
    // a private root that is a symbolic link to the real one: not used
    std::fs::write(&file, &good).unwrap();
    let real = tmp.join("real");
    std::fs::rename(&root, &real).unwrap();
    std::os::unix::fs::symlink(&real, &root).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 1);
    // the intact file back in place: loads
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&real, &root).unwrap();
    let mut emu = fresh(&exits);
    assert_eq!(run(&mut emu, base + 0x5000, exits[1], &mut stack), 12);
    assert_eq!(vmmate_x86::jit::tc_test_counts().0 & 0xffff_ffff, 2);
    let _ = std::fs::remove_dir_all(&tmp);
}
