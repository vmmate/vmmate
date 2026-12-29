//! Offline Metal compilation of generated MSL (Apple's `xcrun metal`, no GPU): the root binding
//! model's output is checked against Apple's compiler without running anything. Shared by
//! vmmate-dxbc's, vmmate-dxil's and vmmate-d3d12's tests through `#[path]`.
#![allow(dead_code, reason = "each test binary uses part of it")]

use std::path::PathBuf;
use std::process::Command;

/// Whether the offline compiler is present (macOS with the Metal toolchain).
pub fn available() -> bool {
    cfg!(target_os = "macos")
        && std::env::var_os("VMMATE_SKIP_METAL_COMPILE").is_none()
        && Command::new("xcrun")
            .args(["-f", "metal"])
            .output()
            .is_ok_and(|o| o.status.success())
}

/// Compiles every (name, MSL) with `xcrun metal -std=metal3.2 -c` in one invocation; returns the
/// compiler's error lines (empty: all compiled), or None when the compiler is absent.
pub fn compile(tag: &str, sources: &[(String, String)]) -> Option<Vec<String>> {
    if !available() || sources.is_empty() {
        eprintln!("{tag}: offline Metal compilation skipped (no xcrun metal)");
        return None;
    }
    let base = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("metalc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for (i, (name, src)) in sources.iter().enumerate() {
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let f = dir.join(format!("{i:04}_{safe}.metal"));
        std::fs::write(&f, src).unwrap();
        files.push(f);
    }
    let out = Command::new("xcrun")
        .args(["metal", "-std=metal3.2", "-c"])
        .args(&files)
        .current_dir(&dir)
        .output()
        .expect("xcrun metal");
    let errors: Vec<String> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.contains("error:"))
        .map(str::to_string)
        .collect();
    if out.status.success() {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        assert!(
            !errors.is_empty(),
            "xcrun metal failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Some(errors)
}

/// The `[[buffer(n)]]`, `[[texture(n)]]` and `[[sampler(n)]]` indices an MSL source declares.
pub fn indices(src: &str, what: &str) -> Vec<u32> {
    let pat = format!("[[{what}(");
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(i) = rest.find(&pat) {
        rest = &rest[i + pat.len()..];
        let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = n.parse() {
            out.push(n);
        }
    }
    out
}
