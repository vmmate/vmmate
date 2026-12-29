//! The persistent translated-code cache is keyed by the host CPU features the translator's
//! emitters test (audit B4): a cache written by a process that had FEAT_AES (AESE
//! inline) or FEAT_ECV (CNTVCTSS_EL0 after LFENCE, M2 and later) is not loaded by a process
//! without it, where those words are undefined instructions (an M1 that opens a prefix made on
//! an M2, or `VMMATE_X86_ECV=0`); the same feature set loads it. The features are
//! process-wide, so each step is this binary run again (`TC_HOSTKEY_CHILD`).

use vmmate_x86::jit::{self, Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// lfence; rdtsc; mov eax, 7; aesenc xmm0, xmm1; add eax, 5: the two instructions whose
/// translation depends on a host feature, and a result in EAX.
const CODE: &[u8] = &[
    0x0f, 0xae, 0xe8, 0x0f, 0x31, 0xb8, 7, 0, 0, 0, 0x66, 0x0f, 0x38, 0xdc, 0xc1, 0x83, 0xc0, 5,
];

/// A fake PE32+ image at a 64 KiB boundary with [`CODE`] at 0x1000: its base. Every process
/// builds the same header, so they share one cache file whatever the base.
fn image() -> u64 {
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
        *(pe.add(8) as *mut u32) = 0x5eed_0b04;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        std::ptr::copy_nonoverlapping(CODE.as_ptr(), p.add(0x1000), CODE.len());
        assert_eq!(
            libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ),
            0
        );
    }
    base
}

/// One process: run the block, report `loaded=<blocks loaded from the cache>`, save.
fn child(no_aes: bool) {
    if no_aes {
        assert!(!jit::without_feat_aes(), "the override precedes has_aes()");
    }
    smc::enable();
    jit::fault::install();
    let base = image();
    let exit = base + 0x1000 + CODE.len() as u64;
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(exit);
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = base + 0x1000;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 508;
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    assert_eq!(cpu.gpr[0], 12);
    println!("loaded={}", jit::tc_test_counts().0 & 0xffff_ffff);
    jit::tc_finish();
}

#[test]
fn a_cache_is_not_loaded_under_other_host_features() {
    if let Ok(kind) = std::env::var("TC_HOSTKEY_CHILD") {
        child(kind == "noaes");
        return;
    }
    let root = std::env::temp_dir().join(format!("vmm-tchostkey-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let exe = std::env::current_exe().unwrap();
    // one process with `env` on top of the cache's settings: the blocks it loaded
    let run = |kind: &str, env: &[(&str, &str)]| -> u64 {
        let mut c = std::process::Command::new(&exe);
        c.args([
            "--exact",
            "a_cache_is_not_loaded_under_other_host_features",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TC_HOSTKEY_CHILD", kind)
        .env("VMMATE_X86_TC", "1")
        .env("VMMATE_X86_TC_KEY", "5eed".repeat(16))
        .env("VMMATE_X86_TC_CHECKPOINT_S", "0")
        .env("VMMATE_X86_TC_GROUP", "0")
        .env("VMMATE_X86_TC_DIR", &root)
        .env_remove("VMMATE_X86_ECV");
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{kind} {env:?}: {}\n{text}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        text.lines()
            // (libtest prints its "test <name> ... " before the child's line, without a newline)
            .find_map(|l| l.split_once("loaded=").map(|x| x.1))
            .unwrap_or_else(|| panic!("{kind}: no count in {text}"))
            .parse()
            .unwrap()
    };
    let dirs = || {
        std::fs::read_dir(&root).map_or(0, |d| {
            d.flatten()
                .filter(|e| {
                    e.file_type().is_ok_and(|t| t.is_dir())
                        && e.file_name().to_str().is_some_and(|n| {
                            n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                })
                .count()
        })
    };
    // this host's features: nothing to load, then the saved block loads in the next process
    assert_eq!(run("host", &[]), 0);
    assert_eq!(dirs(), 1);
    assert_eq!(run("host", &[]), 1, "the same feature set loads it");
    // a process without FEAT_AES: the cached AESE would be undefined there. Not loaded
    // (translated: the helper runs AESENC), and saved under its own key ...
    let mut keys = 1;
    if jit::has_aes() {
        assert_eq!(
            run("noaes", &[]),
            0,
            "a cache made with FEAT_AES, read without"
        );
        keys += 1;
        assert_eq!(dirs(), keys, "its own directory");
        // ... which loads there, and the first one still loads here
        assert_eq!(run("noaes", &[]), 1);
        assert_eq!(run("host", &[]), 1);
    } else {
        eprintln!("note: no FEAT_AES on this host: the step without it did not run");
    }
    // FEAT_ECV (M2 and later; neither an M1 nor qemu's neoverse-v1 has it): with the switch
    // that forces the M1 path the cached CNTVCTSS_EL0 is not loaded either
    if jit::has_ecv() {
        assert_eq!(
            run("host", &[("VMMATE_X86_ECV", "0")]),
            0,
            "made with ECV, read without"
        );
        assert_eq!(dirs(), keys + 1);
        assert_eq!(run("host", &[("VMMATE_X86_ECV", "0")]), 1);
    } else {
        eprintln!("note: no FEAT_ECV on this host: the VMMATE_X86_ECV=0 step did not run");
    }
    let _ = std::fs::remove_dir_all(&root);
}
