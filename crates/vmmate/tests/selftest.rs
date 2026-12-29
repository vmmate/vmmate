//! The full sandbox probe matrix as shipped: `vmmate selftest` runs the probes through
//! the real binary, which also serves as the in-sandbox probe program for the Metal cache
//! (sandbox-extension) probes. The library's unit test cannot run those (its harness is
//! not VMMate), so this is where they are required to be present and to pass.

use std::process::Command;

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "runs the vmmate binary under test, not an engine"
)]
fn selftest_runs_metal_cache_probes_and_all_pass() {
    // Short home: the probe matrix binds a Unix socket under it (SUN_LEN is 104).
    let home = std::path::PathBuf::from(format!("/tmp/vmm-it-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_vmmate"))
        .arg("selftest")
        .env("VMMATE_HOME", &home)
        .env_remove("DIRHELPER_USER_DIR_SUFFIX")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let r: serde_json::Value = serde_json::from_str(&text).unwrap();
    let probes = r["probes"].as_array().unwrap();
    for p in probes {
        assert_eq!(p["denied"], p["expect_denied"], "probe {}", p["name"]);
    }
    let names: Vec<&str> = probes.iter().filter_map(|p| p["name"].as_str()).collect();
    for want in [
        "control: Metal cache: Darwin user cache dir points at it",
        "control: Metal cache: issue its read-write extension",
        "Metal cache: issue extension for the environment root",
        "Metal cache: issue extension for another environment's cache",
        "Metal cache: escape via a symlink planted in it",
        "Metal cache: escape via .. from it",
    ] {
        assert!(names.contains(&want), "missing probe {want:?} in {names:?}");
    }
    assert_eq!(r["passed"], true);
    // containment Phase 1b: the freeze works on this macOS (reported apart from the probes)
    assert_eq!(r["freeze"], true, "{text}");
    assert!(!names.iter().any(|n| n.contains("frozen instance")));
}
