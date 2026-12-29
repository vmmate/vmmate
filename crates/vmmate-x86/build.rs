//! Builds the x86-64 conformance oracle (`oracle/oracle.rs`) for x86_64-apple-darwin with the
//! same rustc, so tests can run snippets under Rosetta 2 as the reference CPU. If that target or
//! Rosetta is missing the oracle path is empty and oracle tests skip (they say so). For the
//! aarch64 Linux test build on an x86_64 Linux host (qemu-user) it builds the oracle for
//! x86_64-unknown-linux-gnu when VMMATE_X86_LINUX_ORACLE=1: the host CPU is the reference there.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[path = "src/jit/tc_fp.rs"]
mod tc_fp;

/// Crates whose `src/`, `Cargo.toml`, and optional `build.rs` feed the emitter fingerprint
/// (`vmmate-x86` and all of its transitive path dependencies).
const FP_CRATES: &[&str] = &[
    "vmmate-pe",
    "vmmate-x86",
    "vmmate-x86-funcdisc",
    "vmmate-bstats",
    "vmmate-cputopo",
    "vmmate-crypto",
    "vmmate-hostcaps",
    "vmmate-peimage",
];

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                assert!(
                    out.pop(),
                    "path traversal above root while resolving {} for FP_CRATES check",
                    path.display()
                );
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn require_regular_file(p: &Path) {
    let m = std::fs::symlink_metadata(p).unwrap_or_else(|e| {
        panic!(
            "missing or unreadable file {} required for emitter fingerprint: {e}",
            p.display()
        )
    });
    assert!(
        !m.file_type().is_symlink(),
        "unexpected symlink {} in emitter fingerprint input",
        p.display()
    );
    assert!(
        m.file_type().is_file(),
        "expected regular file at {} for emitter fingerprint",
        p.display()
    );
}

fn require_dir(p: &Path) {
    let m = std::fs::symlink_metadata(p).unwrap_or_else(|e| {
        panic!(
            "missing or unreadable directory {} required for emitter fingerprint: {e}",
            p.display()
        )
    });
    assert!(
        !m.file_type().is_symlink(),
        "unexpected symlink directory {} in emitter fingerprint tree",
        p.display()
    );
    assert!(
        m.file_type().is_dir(),
        "expected directory at {} for emitter fingerprint",
        p.display()
    );
}

fn verify_fp_crates(crates_dir: &Path) {
    let crates_norm = normalize_lexical(crates_dir);
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    visited.insert("vmmate-x86".to_string());
    queue.push_back("vmmate-x86".to_string());

    while let Some(c) = queue.pop_front() {
        let cdir = crates_norm.join(&c);
        require_dir(&cdir);
        let toml_path = cdir.join("Cargo.toml");
        require_regular_file(&toml_path);
        let text = std::fs::read_to_string(&toml_path).unwrap_or_else(|e| {
            panic!(
                "failed to read {} while verifying FP_CRATES: {e}",
                toml_path.display()
            )
        });
        for rel in tc_fp::parse_cargo_path_deps(&text) {
            let resolved = normalize_lexical(&cdir.join(&rel));
            let Some(parent) = resolved.parent() else {
                panic!(
                    "path dependency `{rel}` in {} resolves outside {}; update FP_CRATES / build.rs",
                    toml_path.display(),
                    crates_norm.display()
                );
            };
            assert_eq!(
                parent,
                crates_norm.as_path(),
                "path dependency `{rel}` in {} resolves to {} (outside {}); update FP_CRATES / build.rs",
                toml_path.display(),
                resolved.display(),
                crates_norm.display()
            );
            let name = resolved
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| {
                    panic!(
                        "non-UTF-8 crate directory name for `{rel}` in {}; update FP_CRATES",
                        toml_path.display()
                    )
                })
                .to_string();
            if visited.insert(name.clone()) {
                queue.push_back(name);
            }
        }
    }

    let mut listed: BTreeSet<String> = BTreeSet::new();
    for &c in FP_CRATES {
        assert!(
            listed.insert(c.to_string()),
            "duplicate entry `{c}` in FP_CRATES; please update FP_CRATES in crates/vmmate-x86/build.rs"
        );
    }
    assert_eq!(
        listed, visited,
        "FP_CRATES in crates/vmmate-x86/build.rs does not match vmmate-x86's transitive path dependencies; please update FP_CRATES"
    );
}

fn collect_tree(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    require_dir(dir);
    println!("cargo:rerun-if-changed={}", dir.display());
    let rd = std::fs::read_dir(dir).unwrap_or_else(|e| {
        panic!(
            "failed to read directory {} for emitter fingerprint: {e}",
            dir.display()
        )
    });
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in rd {
        let e = entry.unwrap_or_else(|e| {
            panic!(
                "failed to read directory entry in {} for emitter fingerprint: {e}",
                dir.display()
            )
        });
        entries.push(e.path());
    }
    entries.sort();
    for p in entries {
        let m = std::fs::symlink_metadata(&p).unwrap_or_else(|e| {
            panic!(
                "failed to stat {} for emitter fingerprint: {e}",
                p.display()
            )
        });
        assert!(
            !m.file_type().is_symlink(),
            "unexpected symlink {} in emitter fingerprint tree",
            p.display()
        );
        if m.file_type().is_dir() {
            collect_tree(&p, root, out);
        } else if m.file_type().is_file() {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        } else {
            panic!(
                "unexpected non-file/non-dir entry {} in emitter fingerprint tree",
                p.display()
            );
        }
    }
}

fn emit_emitter_fingerprint() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let crates_dir = manifest_dir
        .parent()
        .expect("CARGO_MANIFEST_DIR must have parent crates/");
    let ws_root = crates_dir
        .parent()
        .expect("crates/ directory must have workspace root parent");

    verify_fp_crates(crates_dir);

    let mut paths: Vec<(String, PathBuf)> = Vec::new();
    for (rel, p) in [
        ("Cargo.toml".to_string(), ws_root.join("Cargo.toml")),
        ("Cargo.lock".to_string(), ws_root.join("Cargo.lock")),
    ] {
        require_regular_file(&p);
        paths.push((rel, p));
    }
    for &c in FP_CRATES {
        let cdir = crates_dir.join(c);
        require_dir(&cdir);
        let toml = cdir.join("Cargo.toml");
        require_regular_file(&toml);
        paths.push((format!("crates/{c}/Cargo.toml"), toml));

        let build_rs = cdir.join("build.rs");
        match std::fs::symlink_metadata(&build_rs) {
            Ok(m) => {
                assert!(
                    !m.file_type().is_symlink(),
                    "unexpected symlink {} in emitter fingerprint tree",
                    build_rs.display()
                );
                assert!(
                    m.file_type().is_file(),
                    "expected regular file at {} for emitter fingerprint",
                    build_rs.display()
                );
                paths.push((format!("crates/{c}/build.rs"), build_rs));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!(
                "failed to stat {} for emitter fingerprint: {e}",
                build_rs.display()
            ),
        }

        let src = cdir.join("src");
        collect_tree(&src, ws_root, &mut paths);
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(paths.len());
    for (rel, p) in paths {
        println!("cargo:rerun-if-changed={}", p.display());
        let bytes = std::fs::read(&p).unwrap_or_else(|e| {
            panic!(
                "failed to read {} for emitter fingerprint: {e}",
                p.display()
            )
        });
        owned.push((rel, bytes));
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(r, b)| (r.as_str(), b.as_slice()))
        .collect();

    let env_var = |k: &str| {
        println!("cargo:rerun-if-env-changed={k}");
        std::env::var(k).unwrap_or_default()
    };
    let rustc = {
        let r = env_var("RUSTC");
        if r.is_empty() { "rustc".into() } else { r }
    };
    let out = Command::new(&rustc)
        .arg("-vV")
        .output()
        .unwrap_or_else(|e| panic!("failed to run `{rustc} -vV` for emitter fingerprint: {e}"));
    assert!(
        out.status.success(),
        "`{rustc} -vV` failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let rustc_vv = String::from_utf8(out.stdout)
        .unwrap_or_else(|e| panic!("`{rustc} -vV` stdout is not valid UTF-8: {e}"));
    assert!(
        !rustc_vv.trim().is_empty(),
        "`{rustc} -vV` produced empty output"
    );

    let opt_level = env_var("OPT_LEVEL");
    let profile = env_var("PROFILE");
    let debug = env_var("DEBUG");
    let target = env_var("TARGET");
    let encoded_rustflags = env_var("CARGO_ENCODED_RUSTFLAGS");

    println!("cargo:rerun-if-env-changed=CARGO_CFG_DEBUG_ASSERTIONS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_OVERFLOW_CHECKS");
    let mut cfg_owned: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with("CARGO_CFG_"))
        .collect();
    cfg_owned.sort();
    for (k, _) in &cfg_owned {
        println!("cargo:rerun-if-env-changed={k}");
    }
    let cfg_refs: Vec<(&str, &str)> = cfg_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_TEST_HOOKS");
    let mut feat_owned: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with("CARGO_FEATURE_"))
        .collect();
    feat_owned.sort();
    for (k, _) in &feat_owned {
        println!("cargo:rerun-if-env-changed={k}");
    }
    let feat_refs: Vec<(&str, &str)> = feat_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let fp = tc_fp::compute_hex32(
        &refs,
        &tc_fp::BuildEnv {
            rustc_vv: &rustc_vv,
            opt_level: &opt_level,
            profile: &profile,
            debug: &debug,
            target: &target,
            encoded_rustflags: &encoded_rustflags,
            cfgs: &cfg_refs,
            features: &feat_refs,
        },
    );
    println!("cargo:rustc-env=VMMATE_X86_EMITTER_FP={fp}");
}

fn main() {
    emit_emitter_fingerprint();
    println!("cargo:rerun-if-changed=oracle/oracle.rs");
    println!("cargo:rerun-if-changed=oracle/kernels.s");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let exe = out.join("x86-oracle");
    let host = std::env::var("HOST").unwrap_or_default();
    println!("cargo:rerun-if-env-changed=VMMATE_X86_LINUX_ORACLE");
    let target = std::env::var("TARGET").unwrap_or_default();
    // opt-in: the host CPU is not Rosetta (an AMD host differs in NaN signs, the XSAVE header,
    // FNSTENV's reserved bytes and a failing 32-bit CMPXCHG's destination),
    // so the oracle tests the emulator was calibrated on would report those as mismatches
    let linux_oracle = std::env::var("VMMATE_X86_LINUX_ORACLE").as_deref() == Ok("1");
    // The reference CPU: Rosetta 2 on the Mac; on an x86_64 Linux host building the aarch64
    // Linux test build (run under qemu-user) the host CPU itself.
    let oracle_target = match (host.as_str(), target.as_str()) {
        ("aarch64-apple-darwin", _) => Some("x86_64-apple-darwin"),
        ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu") if linux_oracle => {
            Some("x86_64-unknown-linux-gnu")
        }
        _ => None,
    };
    let mut built = false;
    if let Some(oracle_target) = oracle_target {
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(rustc)
            .args([
                "--edition",
                "2024",
                "--target",
                oracle_target,
                "-C",
                "opt-level=2",
                "-o",
            ])
            .arg(&exe)
            .arg("oracle/oracle.rs")
            .env_remove("RUSTC_WRAPPER")
            .status();
        built = matches!(status, Ok(s) if s.success());
        if !built {
            println!(
                "cargo:warning=x86 oracle not built ({oracle_target} target missing?): oracle tests will skip"
            );
        }
    }
    let path = if built {
        exe.display().to_string()
    } else {
        String::new()
    };
    println!("cargo:rustc-env=VMMATE_X86_ORACLE={path}");
}
