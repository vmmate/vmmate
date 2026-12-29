//! The persistent cache's exit is bounded (x86-emulator.md 10.35): one deadline for the whole
//! exit; a file another process holds locked is tried again after the others until then, and
//! what is not written by then is dropped and counted (translated again later). A checkpoint that finds a file locked puts the blocks
//! back and writes them once the lock is free. Two processes writing one cache file at the
//! same time both get their blocks into it. Its own test binary: the cache mode is
//! process-wide; checkpoints are run by hand (`VMMATE_X86_TC_CHECKPOINT_S=0`). The two-process
//! test runs this binary again as its writers (`TC_EXIT_CHILD`).

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use vmmate_x86::jit::{self, Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SIZE: u64 = 0x20000;

/// A fake PE32+ image at a 64 KiB boundary (at `want` if given): (base, size).
fn image(want: Option<u64>, code: &[(u64, &[u8])]) -> (u64, u64) {
    // SAFETY: a fresh anonymous mapping (a hint only, never MAP_FIXED), trimmed to a 64 KiB
    // aligned image below.
    let m = unsafe {
        libc::mmap(
            want.map_or(std::ptr::null_mut(), |a| a as *mut libc::c_void),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    if let Some(a) = want {
        assert_eq!(base, a, "the image's address hint was not honoured");
    }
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
    // SAFETY: our own mapping.
    let r = unsafe { libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ) };
    assert_eq!(r, 0);
    (base, SIZE)
}

/// Run the block at `rva` (`mov eax, 7; add eax, 5`) to its exit.
fn run_at(emu: &mut Emulator, base: u64, rva: u64) {
    let mut stack = vec![0u64; 512];
    let exit = base + rva + 8;
    emu.add_exit(exit);
    let mut cpu = CpuState::new();
    cpu.rip = base + rva;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    assert_eq!(cpu.gpr[0], 12);
}

const CODE: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];

fn rvas_of(k: u64) -> Vec<u64> {
    (0..4).map(|j| 0x1000 + 0x100 * (4 * k + j)).collect()
}

fn setup(root: &std::path::Path) {
    // SAFETY: set before any thread or Jit reads them (one test thread in this binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "save");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_DIR", root);
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
    }
    smc::enable();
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

/// An exclusive flock on `<file>.lock` through a descriptor of its own (as another process's).
struct Held(#[allow(dead_code, reason = "held for its flock")] std::fs::File);

fn hold(file: &std::path::Path) -> Held {
    let mut p = file.as_os_str().to_owned();
    p.push(".lock");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(p)
        .unwrap();
    // SAFETY: flock on our own descriptor.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(r, 0);
    Held(f)
}

fn sorted(mut v: Vec<u32>) -> Vec<u32> {
    v.sort_unstable();
    v
}

/// One writer of the two-process test: records its blocks, then checkpoints at the agreed
/// moments, together with the other writer.
fn child(k: u64, base: u64, start_ms: u64) {
    let blocks: Vec<(u64, &[u8])> = (0..8).map(|j| (0x1000 + 0x100 * j, CODE)).collect();
    let (b, _) = image(Some(base), &blocks);
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    // 4 rounds: each writer adds one of its own blocks, both checkpoint at the same instant
    for (round, rva) in rvas_of(k).into_iter().enumerate() {
        run_at(&mut emu, b, rva);
        let at =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(start_ms + 300 * round as u64);
        if let Ok(d) = at.duration_since(std::time::SystemTime::now()) {
            std::thread::sleep(d);
        }
        assert_eq!(
            jit::tc_test_checkpoint(true),
            jit::TcCkpt::Done {
                wrote: true,
                left: 0
            }
        );
    }
    jit::tc_finish();
}

#[test]
fn exit_is_bounded_and_locked_blocks_are_requeued() {
    if let Ok(v) = std::env::var("TC_EXIT_CHILD") {
        let mut f = v.split(',').map(|x| x.parse::<u64>().unwrap());
        let (k, base, start) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap());
        let root = std::env::var_os("TC_EXIT_ROOT").unwrap();
        setup(std::path::Path::new(&root));
        child(k, base, start);
        return;
    }
    let root = std::env::temp_dir().join(format!("vmm-tcexit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    setup(&root);
    // every delta written at once (no deferral)
    jit::tc_test_defer_params(u64::MAX, 0, 0, 0);
    let blocks: Vec<(u64, &[u8])> = (0..8).map(|j| (0x1000 + 0x100 * j, CODE)).collect();
    let (base, _) = image(None, &blocks);
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    let done = |wrote, left| jit::TcCkpt::Done { wrote, left };

    // 1. the file appears
    run_at(&mut emu, base, 0x1000);
    assert_eq!(jit::tc_test_checkpoint(false), done(true, 0));
    let files = tc_files(&root);
    assert_eq!(files.len(), 1);
    let file = &files[0];
    let cfg = Config::default();
    assert_eq!(jit::tc_test_file_rvas(file, &cfg), Some(vec![0x1000]));

    // 2. its lock held elsewhere: the checkpoint writes nothing and keeps the blocks
    run_at(&mut emu, base, 0x1100);
    run_at(&mut emu, base, 0x1200);
    let held = hold(file);
    assert_eq!(jit::tc_test_checkpoint(false), done(false, 2));
    assert_eq!(jit::tc_test_file_rvas(file, &cfg), Some(vec![0x1000]));
    drop(held);
    // ... and writes them once the lock is free
    assert_eq!(jit::tc_test_checkpoint(false), done(true, 0));
    assert_eq!(
        jit::tc_test_file_rvas(file, &cfg),
        Some(vec![0x1000, 0x1100, 0x1200])
    );

    // 3. the exit with the lock held throughout: it tries the file again until its 1.5 s bound
    // (one bound for the whole exit; it was 5 s per file before), then drops and counts it
    run_at(&mut emu, base, 0x1300);
    let held = hold(file);
    let (locked0, late0, dropped0, _) = jit::tc_test_exit_stats();
    let t = std::time::Instant::now();
    jit::tc_finish();
    let took = t.elapsed();
    drop(held);
    assert!(
        took >= std::time::Duration::from_millis(1400)
            && took < std::time::Duration::from_millis(1800),
        "exit took {took:?}"
    );
    let (locked, late, dropped, _) = jit::tc_test_exit_stats();
    assert_eq!(
        (locked - locked0, late - late0, dropped - dropped0),
        (1, 0, 1)
    );
    assert_eq!(
        jit::tc_test_file_rvas(file, &cfg),
        Some(vec![0x1000, 0x1100, 0x1200])
    );
    // the lock freed during the exit (a sibling process's write ends): the exit writes the file
    run_at(&mut emu, base, 0x1500);
    let held = hold(file);
    let t = std::time::Instant::now();
    let freer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(held);
    });
    jit::tc_finish();
    let took = t.elapsed();
    freer.join().unwrap();
    assert!(
        took >= std::time::Duration::from_millis(190)
            && took < std::time::Duration::from_millis(1500),
        "exit took {took:?}"
    );
    assert_eq!(jit::tc_test_exit_stats().0, locked);
    assert_eq!(
        jit::tc_test_file_rvas(file, &cfg),
        Some(vec![0x1000, 0x1100, 0x1200, 0x1500])
    );
    let (locked, late, dropped, _) = jit::tc_test_exit_stats();
    // after the exit began, checkpoints do nothing
    assert_eq!(jit::tc_test_checkpoint(true), jit::TcCkpt::Busy);
    // past the exit's bound (here 0 ms) no file is started: dropped and counted
    run_at(&mut emu, base, 0x1400);
    // SAFETY: no other thread reads the environment now (no checkpoint thread).
    unsafe { std::env::set_var("VMMATE_X86_TC_EXIT_MS", "0") };
    jit::tc_finish();
    // SAFETY: as above.
    unsafe { std::env::remove_var("VMMATE_X86_TC_EXIT_MS") };
    let (locked2, late2, dropped2, _) = jit::tc_test_exit_stats();
    assert_eq!(
        (locked2 - locked, late2 - late, dropped2 - dropped),
        (0, 1, 1)
    );
    assert_eq!(
        jit::tc_test_file_rvas(file, &cfg),
        Some(vec![0x1000, 0x1100, 0x1200, 0x1500])
    );

    // 4. two processes write one file at the same time: both writers' blocks are in it, and it
    // validates (header MAC and every record's tag)
    let _ = std::fs::remove_dir_all(&root);
    let want = 0x3000_0000_0000u64;
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 1500;
    let exe = std::env::current_exe().unwrap();
    let kids: Vec<_> = (0..2u64)
        .map(|k| {
            let c = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "exit_is_bounded_and_locked_blocks_are_requeued",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("TC_EXIT_CHILD", format!("{k},{want},{start}"))
                .env("TC_EXIT_ROOT", &root)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::thread::spawn(move || c.wait_with_output().unwrap())
        })
        .collect();
    for (k, t) in kids.into_iter().enumerate() {
        let out = t.join().unwrap();
        assert!(
            out.status.success(),
            "writer {k}: {}\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let files = tc_files(&root);
    assert_eq!(files.len(), 1, "{files:?}");
    let all: Vec<u32> = (0..2).flat_map(rvas_of).map(|r| r as u32).collect();
    assert_eq!(
        jit::tc_test_file_rvas(&files[0], &cfg).map(sorted),
        Some(sorted(all))
    );
    let _ = std::fs::remove_dir_all(&root);
}
