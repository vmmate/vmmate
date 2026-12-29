//! Profile-guided hot-function pre-translation (`VMMATE_X86_TC_HOTPROF=1`):
//! - default off: writes no `<root>/hot/` files;
//! - on: tc checkpoint/exit writes `<root>/hot/<fid>.hp` (never on a guest thread), HMAC-signed
//!   under `VMMATE_X86_TC_KEY` with domain `VMMXTCHP`, capped at 4096 RVAs and 32 KiB read;
//! - on a cold launch (missing `.tc`), `ahead` queues the image's `.hp` functions first, mapping
//!   each RVA to its enclosing `.pdata` function and ignoring tampered, oversized, foreign-fid,
//!   out-of-image, or writable-section RVAs.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::{self, ahead};

fn run_child(kind: &str, root: &std::path::Path, env: &[(&str, &str)]) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut c = std::process::Command::new(&exe);
    c.args([
        "--exact",
        "hotprof_child_entry",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("TC_HOTPROF_CHILD", kind)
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
    text
}

fn build_funs() -> Vec<Fun> {
    // 64 independent leaf functions in .text (primary .pdata) + 1 in .wtext (writable).
    let mut funs: Vec<Fun> = (0..64u32)
        .map(|i| {
            let rva = TEXT + SLOT * i;
            let mut c = vec![0x90; 16];
            c.push(0xb8);
            c.extend((0x100 + i).to_le_bytes());
            c.push(0xc3);
            Fun {
                rva,
                code: c,
                unwind: Unwind::Primary,
            }
        })
        .collect();
    funs.push(Fun {
        rva: WTEXT,
        code: vec![0xb8, 0x99, 0, 0, 0, 0xc3],
        unwind: Unwind::Primary,
    });
    funs
}

#[test]
fn hotprof_child_entry() {
    let Ok(kind) = std::env::var("TC_HOTPROF_CHILD") else {
        return;
    };
    jit::smc::enable();
    jit::fault::install();
    let funs = build_funs();
    let stamp = if kind == "record_other" {
        0x5eed_9999
    } else {
        0x5eed_0485
    };
    let base = image(stamp, &funs, &[], TEXT);
    match kind.as_str() {
        "record" | "record_other" => {
            ahead::test_force(Some(false));
            let mut emu = emulator(base);
            // Execute two far functions in specific order: index 50, then index 30.
            let r50 = TEXT + SLOT * 50;
            let r30 = TEXT + SLOT * 30;
            assert_eq!(call(&mut emu, base, r50, 0), 0x100 + 50);
            assert_eq!(call(&mut emu, base, r30, 0), 0x100 + 30);
            jit::tc_finish();
            println!("recorded=ok");
        }
        "check_starts" => {
            ahead::test_force(Some(true));
            let _emu = emulator(base);
            let (starts, _) =
                ahead::test_starts(base + TEXT as u64, base + TEXT as u64).expect("starts");
            let rvas: Vec<u32> = starts
                .iter()
                .take(4)
                .map(|&(a, _)| (a - base) as u32)
                .collect();
            let has_wtext = starts.iter().any(|&(a, _)| a == base + WTEXT as u64);
            let has_oob = starts.iter().any(|&(a, _)| a < base || a >= base + SIZE);
            println!(
                "starts={},{},{},{}",
                rvas.first().copied().unwrap_or(0),
                rvas.get(1).copied().unwrap_or(0),
                rvas.get(2).copied().unwrap_or(0),
                rvas.get(3).copied().unwrap_or(0),
            );
            println!("has_wtext={has_wtext}");
            println!("has_oob={has_oob}");
        }
        "write_bad_rvas" => {
            ahead::test_force(Some(false));
            let _emu = emulator(base);
            // Signed .hp with invalid RVAs (0, out-of-image, writable .wtext, non-exec .rdata)
            // mixed with a mid-function RVA inside .pdata function 40 and entry of function 20.
            let r40_mid = TEXT + SLOT * 40 + 8;
            let r20 = TEXT + SLOT * 20;
            let rvas = [
                0,
                0xdead_beef,
                SIZE as u32 + 0x100,
                WTEXT,
                RDATA,
                r40_mid,
                r20,
            ];
            assert!(jit::tc_test_write_hp(base, &rvas));
            println!("wrote_bad=ok");
        }
        other => panic!("unknown child kind {other}"),
    }
}

fn parse_starts(text: &str) -> [u32; 4] {
    let line = text
        .lines()
        .find_map(|l| l.split_once("starts=").map(|x| x.1))
        .unwrap_or_else(|| panic!("no starts= in {text}"));
    let v: Vec<u32> = line.split(',').map(|s| s.parse().unwrap()).collect();
    [v[0], v[1], v[2], v[3]]
}

fn hp_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let hot = root.join("hot");
    std::fs::read_dir(&hot)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("hp"))
        .collect()
}

fn remove_tc_dirs(root: &std::path::Path) {
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name();
        if e.file_type().is_ok_and(|t| t.is_dir())
            && name
                .to_str()
                .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

#[test]
fn hotprof_default_off_writes_no_hot_dir() {
    let root = std::env::temp_dir().join(format!("vmm-tchp-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    run_child("record", &root, &[]);
    assert!(
        !root.join("hot").exists(),
        "hot/ must not be created when HOTPROF is unset"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hotprof_records_and_ahead_prioritizes_on_cold_launch() {
    let root = std::env::temp_dir().join(format!("vmm-tchp-prio-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    run_child("record", &root, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let hps = hp_files(&root);
    assert_eq!(hps.len(), 1, "expected 1 .hp file in hot/, got {hps:?}");

    // Simulate an emitter update that invalidates all .tc directories: hot/ survives.
    remove_tc_dirs(&root);
    assert_eq!(hp_files(&root).len(), 1, ".hp must survive key-dir removal");

    let text = run_child("check_starts", &root, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let top = parse_starts(&text);
    let r50 = TEXT + SLOT * 50;
    let r30 = TEXT + SLOT * 30;
    assert_eq!(
        (top[0], top[1]),
        (r50, r30),
        "ahead must queue .hp functions first in first-translation order, got {top:x?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hotprof_ignores_tampered_oversized_and_foreign_fid() {
    let root = std::env::temp_dir().join(format!("vmm-tchp-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    run_child("record", &root, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let hps = hp_files(&root);
    assert_eq!(hps.len(), 1, "expected 1 .hp file");
    let hp_path = hps[0].clone();
    let good = std::fs::read(&hp_path).unwrap();
    remove_tc_dirs(&root);

    let r50 = TEXT + SLOT * 50;
    let near0 = TEXT;

    // 1. Tampered byte -> ignored, falls back to distance-sorted order (TEXT first).
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xff;
    std::fs::write(&hp_path, &bad).unwrap();
    let top = parse_starts(&run_child(
        "check_starts",
        &root,
        &[("VMMATE_X86_TC_HOTPROF", "1")],
    ));
    assert_eq!(top[0], near0, "tampered .hp must be ignored, got {top:x?}");

    // 2. Oversized (> 32 KiB) -> ignored.
    let mut big = good.clone();
    big.resize(40 * 1024, 0);
    std::fs::write(&hp_path, &big).unwrap();
    let top = parse_starts(&run_child(
        "check_starts",
        &root,
        &[("VMMATE_X86_TC_HOTPROF", "1")],
    ));
    assert_eq!(top[0], near0, "oversized .hp must be ignored, got {top:x?}");

    // 3. Foreign-fid .hp (validly signed for another image, copied onto this image's path) -> ignored.
    let root2 = std::env::temp_dir().join(format!("vmm-tchp-other-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root2);
    run_child("record_other", &root2, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let other_hps = hp_files(&root2);
    assert_eq!(other_hps.len(), 1);
    let foreign = std::fs::read(&other_hps[0]).unwrap();
    std::fs::write(&hp_path, &foreign).unwrap();
    let top = parse_starts(&run_child(
        "check_starts",
        &root,
        &[("VMMATE_X86_TC_HOTPROF", "1")],
    ));
    assert_eq!(
        top[0], near0,
        "foreign-fid .hp must be ignored, got {top:x?}"
    );

    // Sanity: restoring the valid .hp prioritizes r50 again.
    std::fs::write(&hp_path, &good).unwrap();
    let top = parse_starts(&run_child(
        "check_starts",
        &root,
        &[("VMMATE_X86_TC_HOTPROF", "1")],
    ));
    assert_eq!(top[0], r50);

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}

#[test]
fn hotprof_survives_tc_cap_eviction() {
    let root = std::env::temp_dir().join(format!("vmm-tchp-evict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Cap = 0 MiB evicts .tc files at write time, while hot/ lives independently.
    run_child(
        "record",
        &root,
        &[
            ("VMMATE_X86_TC_HOTPROF", "1"),
            ("VMMATE_X86_TC_CAP_MIB", "0"),
        ],
    );
    assert_eq!(
        hp_files(&root).len(),
        1,
        ".hp must survive .tc eviction when CAP_MIB=0"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hotprof_maps_mid_function_to_pdata_and_ignores_invalid_rvas() {
    let root = std::env::temp_dir().join(format!("vmm-tchp-oob-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    run_child("write_bad_rvas", &root, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let text = run_child("check_starts", &root, &[("VMMATE_X86_TC_HOTPROF", "1")]);
    let top = parse_starts(&text);
    let r40 = TEXT + SLOT * 40;
    let r20 = TEXT + SLOT * 20;
    assert_eq!(
        (top[0], top[1]),
        (r40, r20),
        "mid-function RVA must map to enclosing .pdata start and invalid RVAs must be ignored, got {top:x?}"
    );
    assert!(
        text.contains("has_wtext=false"),
        "writable-section RVA must not appear in starts:\n{text}"
    );
    assert!(
        text.contains("has_oob=false"),
        "out-of-image RVA must not appear in starts:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
