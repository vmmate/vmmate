//! Stable x86 translation-cache key (`VMMATE_X86_TC_STABLEKEY=1`):
//! - default off: bit-identical to the legacy `build_id()` key;
//! - on: distinct domain so stable-key and legacy directories never collide, uses the
//!   `build.rs` emitter fingerprint + `cfg!(feature = "test-hooks")` in place of `build_id()`,
//!   preserves all Config levers (including `rmw_pend`), and keeps i386 native-binding digests
//!   stable across shifted host function addresses.

use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet, WINDOW_PRE};
use vmmate_x86::jit::{self, Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const CODE64: &[u8] = &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0x83, 0xc0, 0x01, 0xc3];

/// A fake PE32+ image at a 64 KiB boundary with [`CODE64`] at 0x1000.
fn image64() -> u64 {
    const SIZE: u64 = 0x20000;
    // SAFETY: fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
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
        *(pe.add(8) as *mut u32) = 0x5eed_0484;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        *(pe.add(24 + 60) as *mut u32) = 0x400;
        std::ptr::copy_nonoverlapping(CODE64.as_ptr(), p.add(0x1000), CODE64.len());
        assert_eq!(
            libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ),
            0
        );
    }
    base
}

#[inline(never)]
unsafe extern "C" fn native_fn_a(
    _st: *mut CpuState,
    _esp: u64,
    _ecx: u64,
    _edx: u64,
    _ctx: u64,
) -> NativeRet {
    std::hint::black_box(0xa_u32);
    NativeRet::ret(42, 0)
}

#[inline(never)]
unsafe extern "C" fn native_fn_b(
    _st: *mut CpuState,
    _esp: u64,
    _ecx: u64,
    _edx: u64,
    _ctx: u64,
) -> NativeRet {
    std::hint::black_box(0xb_u32);
    NativeRet::ret(42, 0)
}

/// Codegen-key subdirectory names under `root` (32 hex digits), excluding siblings like `hot/`.
fn key_dirs(root: &std::path::Path) -> Vec<String> {
    let mut dirs: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    dirs.sort();
    dirs
}

fn run_child(kind: &str, root: &std::path::Path, env: &[(&str, &str)]) -> (u64, u64, Vec<String>) {
    let exe = std::env::current_exe().unwrap();
    let mut c = std::process::Command::new(&exe);
    c.args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env("TC_STABLEKEY_CHILD", kind)
        .env("VMMATE_X86_TC", "1")
        .env("VMMATE_X86_TC_KEY", "5eed".repeat(16))
        .env("VMMATE_X86_TC_CHECKPOINT_S", "0")
        .env("VMMATE_X86_TC_GROUP", "0")
        .env("VMMATE_X86_TC_DIR", root)
        .env_remove("VMMATE_X86_TC_STABLEKEY")
        .env_remove("VMMATE_X86_TC_HOTPROF");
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
    let loaded: u64 = text
        .lines()
        .find_map(|l| l.split_once("loaded=").map(|x| x.1))
        .unwrap_or_else(|| panic!("{kind}: no loaded= in {text}"))
        .parse()
        .unwrap();
    let digest_refused: u64 = text
        .lines()
        .find_map(|l| l.split_once("digest_refused=").map(|x| x.1))
        .unwrap_or("0")
        .parse()
        .unwrap();
    let dirs = key_dirs(root);
    (loaded, digest_refused, dirs)
}

#[test]
fn child_entry() {
    let Ok(kind) = std::env::var("TC_STABLEKEY_CHILD") else {
        return;
    };
    smc::enable();
    jit::fault::install();
    if let Ok(hex_bid) = std::env::var("TC_STABLEKEY_BID") {
        let b = u8::from_str_radix(&hex_bid, 16).unwrap();
        jit::tc_test_set_build_id(Some([b; 16]));
    }
    match kind.as_str() {
        "x64" | "x64_rmw_on" | "x64_rmw_off" => {
            let base = image64();
            let exit = base + 0x1000 + CODE64.len() as u64 - 1;
            let cfg = match kind.as_str() {
                "x64_rmw_on" => Config {
                    rmw_pend: true,
                    ..Config::default()
                },
                "x64_rmw_off" => Config {
                    rmw_pend: false,
                    ..Config::default()
                },
                _ => Config::default(),
            };
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(exit);
            let mut stack = vec![0u64; 512];
            let mut cpu = CpuState::new();
            cpu.rip = base + 0x1000;
            cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 508;
            // SAFETY: code and stack are ours.
            let e = unsafe { emu.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(exit));
            assert_eq!(cpu.gpr[0], 43);
            let (l, r, _, _) = jit::tc_test_counts();
            println!("loaded={}", l & 0xffff_ffff);
            println!("digest_refused={}", r[4]);
            jit::tc_finish();
        }
        "native_a" | "native_b" | "native_other" => {
            let base = image64();
            let exit = base + 0x1000 + CODE64.len() as u64 - 1;
            let bind_addr = base + 0x1080;
            // SAFETY: inside our mapped image64.
            let head = unsafe { std::ptr::read_unaligned((bind_addr - WINDOW_PRE) as *const u128) };
            let f = if kind == "native_a" {
                native_fn_a as vmmate_x86::jit::native::NativeFn
            } else {
                native_fn_b as vmmate_x86::jit::native::NativeFn
            };
            let export = if kind == "native_other" {
                "ntdll.dll!RtlOther"
            } else {
                "ntdll.dll!RtlTest"
            };
            let mut emu = Emulator::with_config(Mode::Jit, Config::default());
            emu.add_exit(exit);
            let nb = NativeBind {
                f: Some(f),
                ctx: 0,
                intrinsic: Intrinsic::None,
                leaf: true,
                head,
                keep: u128::MAX,
                aux: 0,
                thunk: 0,
                thunk_expect: 0,
                stable_id: NativeBind::stable_id_of("provider", export, 5, 0, false),
            };
            assert!(emu.bind_native(bind_addr, nb));
            let mut stack = vec![0u64; 512];
            let mut cpu = CpuState::new();
            cpu.rip = base + 0x1000;
            cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 508;
            // SAFETY: code and stack are ours.
            let e = unsafe { emu.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(exit));
            assert_eq!(cpu.gpr[0], 43);
            let (l, r, _, _) = jit::tc_test_counts();
            println!("loaded={}", l & 0xffff_ffff);
            println!("digest_refused={}", r[4]);
            jit::tc_finish();
        }
        other => panic!("unknown child kind {other}"),
    }
}

#[test]
fn emitter_fp_env_var_is_32_hex_digits() {
    let fp = env!("VMMATE_X86_EMITTER_FP");
    assert_eq!(fp.len(), 32, "expected 32 hex digits, got {fp:?}");
    assert!(
        fp.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "expected lowercase hex, got {fp:?}"
    );
    assert!(
        fp.bytes().any(|b| b != b'0'),
        "fingerprint must be non-zero"
    );
}

#[test]
fn stablekey_unset_matches_legacy_key_byte_for_byte() {
    let root = std::env::temp_dir().join(format!("vmm-tcsk-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (l1, _, dirs1) = run_child("x64", &root, &[]);
    assert_eq!(l1, 0);
    assert_eq!(dirs1.len(), 1);
    let (l2, _, dirs2) = run_child("x64", &root, &[("VMMATE_X86_TC_STABLEKEY", "0")]);
    assert_eq!(
        l2, 1,
        "STABLEKEY=0 must load cache written with STABLEKEY unset"
    );
    assert_eq!(dirs2, dirs1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stablekey_uses_distinct_domain_from_legacy() {
    let root = std::env::temp_dir().join(format!("vmm-tcsk-dom-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (l0, _, dirs0) = run_child("x64", &root, &[]);
    assert_eq!(l0, 0);
    assert_eq!(dirs0.len(), 1);
    let (l1, _, dirs1) = run_child("x64", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(l1, 0, "STABLEKEY=1 must never load a legacy build-id cache");
    assert_eq!(
        dirs1.len(),
        2,
        "STABLEKEY=1 must use a distinct directory from legacy: {dirs1:?}"
    );
    let (l2, _, dirs2) = run_child("x64", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(
        l2, 1,
        "second VMMATE_X86_TC_STABLEKEY=1 run must load STABLEKEY cache"
    );
    assert_eq!(dirs2.len(), 2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stablekey_rmw_pend_flip_changes_key() {
    let root = std::env::temp_dir().join(format!("vmm-tcsk-rmw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (_, _, d_leg) = run_child("x64_rmw_off", &root, &[]);
    let (l1, _, d_off) = run_child("x64_rmw_off", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(l1, 0);
    assert_eq!(
        d_off.len(),
        2,
        "stable key must differ from legacy: {d_leg:?} vs {d_off:?}"
    );
    let (l2, _, d_on) = run_child("x64_rmw_on", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(l2, 0, "rmw_pend flip must not load the other key's cache");
    assert_eq!(
        d_on.len(),
        3,
        "rmw_pend flip must create a distinct stable key dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn i386_native_binding_digest_stable_across_shifted_fn_addr() {
    let root = std::env::temp_dir().join(format!("vmm-tcsk-i386-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    assert_ne!(
        native_fn_a as *const () as usize, native_fn_b as *const () as usize,
        "test functions must have distinct host addresses"
    );
    let (l1, r1, _) = run_child("native_a", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(l1, 0);
    assert_eq!(r1, 0);
    // Run 2 binds native_fn_b (shifted host fn address) for the same logical export.
    // On unmodified code, tc::digest mixes (f - digest), refusing the cached block with Refuse::Digest!
    let (l2, r2, _) = run_child("native_b", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert!(
        l2 >= 1 && r2 == 0,
        "expected warm load across shifted native binding address, got loaded={l2} digest_refused={r2}"
    );
    // Different binding identity under STABLEKEY=1 is still refused with Refuse::Digest.
    let (l3, r3, _) = run_child("native_other", &root, &[("VMMATE_X86_TC_STABLEKEY", "1")]);
    assert_eq!(l3, 0);
    assert_eq!(r3, 1, "different stable_id must trigger Refuse::Digest");

    // With STABLEKEY=0 (legacy), shifted fn address is refused with Refuse::Digest as before.
    let root_leg = std::env::temp_dir().join(format!("vmm-tcsk-i386-leg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root_leg);
    let (ll1, _, _) = run_child("native_a", &root_leg, &[]);
    assert_eq!(ll1, 0);
    let (ll2, rl2, _) = run_child("native_b", &root_leg, &[]);
    assert_eq!(ll2, 0);
    assert_eq!(rl2, 1, "legacy digest must still refuse shifted fn pointer");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root_leg);
}

#[test]
fn stablekey_survives_simulated_build_id_change() {
    let root = std::env::temp_dir().join(format!("vmm-tcsk-bid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    // Under STABLEKEY=1, a build_id change (unrelated-crate rebuild) keeps the same key and loads warm.
    let (l1, _, d1) = run_child(
        "x64",
        &root,
        &[("VMMATE_X86_TC_STABLEKEY", "1"), ("TC_STABLEKEY_BID", "11")],
    );
    assert_eq!(l1, 0);
    assert_eq!(d1.len(), 1);
    let (l2, _, d2) = run_child(
        "x64",
        &root,
        &[("VMMATE_X86_TC_STABLEKEY", "1"), ("TC_STABLEKEY_BID", "22")],
    );
    assert_eq!(
        l2, 1,
        "STABLEKEY=1 must load warm cache across build_id change"
    );
    assert_eq!(d2, d1, "same key directory across build_id change");

    // Under STABLEKEY=0 (legacy), changing build_id misses and creates a new directory.
    let root_leg = std::env::temp_dir().join(format!("vmm-tcsk-bid-leg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root_leg);
    let (ll1, _, dl1) = run_child("x64", &root_leg, &[("TC_STABLEKEY_BID", "11")]);
    assert_eq!(ll1, 0);
    assert_eq!(dl1.len(), 1);
    let (ll2, _, dl2) = run_child("x64", &root_leg, &[("TC_STABLEKEY_BID", "22")]);
    assert_eq!(ll2, 0, "legacy key must miss on build_id change");
    assert_eq!(dl2.len(), 2, "legacy key must create a second directory");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root_leg);
}
