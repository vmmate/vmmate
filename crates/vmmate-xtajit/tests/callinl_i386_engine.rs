//! Engine-side tests for tier-1 CALLINL on i386 (`vmmate_xtajit::i386_config()`):
//! - Default-on `call_inline`, default-off `call_inline_big == 0`, `VMMATE_X86_CALLINL=0` kill
//!   switch, and explicit `VMMATE_X86_CALLINL_BIG=<n>` opt-in (runs on macOS and Linux).
//! - Drift pin ensuring `vmmate_x86::testkit::i386_engine_config()` (used by `vmmate-x86`'s
//!   `tests/callinl_i386.rs` execution tests under `scripts/x86-linux-jit-tests.py`) stays
//!   field-for-field identical to `vmmate_xtajit::i386_config()` when the environment is unset.

use vmmate_x86::jit::Config;

#[test]
fn i386_engine_config_has_call_inline_on_and_big_off() {
    if let Ok(v) = std::env::var("VMMATE_X86_CALLINL") {
        assert_eq!(
            vmmate_xtajit::i386_config().call_inline,
            v != "0",
            "VMMATE_X86_CALLINL={v}"
        );
        return;
    }
    if let Ok(v) = std::env::var("VMMATE_X86_CALLINL_BIG") {
        let want = v
            .trim()
            .parse::<u32>()
            .map_or(0, |n| n.min(vmmate_x86::jit::CALL_INLINE_BIG));
        assert_eq!(
            vmmate_xtajit::i386_config().call_inline_big,
            want,
            "VMMATE_X86_CALLINL_BIG={v}"
        );
        return;
    }
    let c = vmmate_xtajit::i386_config();
    assert!(c.bits32, "i386_config must set bits32");
    assert!(
        c.call_inline,
        "engine i386 Config must have call_inline on by default: {c:?}"
    );
    assert_eq!(
        c.call_inline_big, 0,
        "engine i386 Config must keep call_inline_big 0 when unset: {c:?}"
    );
    assert!(
        c.call_inline_unit && c.call_inline_x87 && c.flags2 && c.statemap && c.fscope != 0,
        "expected default-on i386 lever set: {c:?}"
    );
    // Verify VMMATE_X86_CALLINL=0 kill switch in a fresh process.
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "i386_engine_config_has_call_inline_on_and_big_off",
        ])
        .env("VMMATE_X86_CALLINL", "0")
        .output()
        .expect("spawn kill-switch check");
    assert!(
        out.status.success(),
        "kill-switch check failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Verify an explicit VMMATE_X86_CALLINL_BIG value is still honoured on i386.
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "i386_engine_config_has_call_inline_on_and_big_off",
        ])
        .env("VMMATE_X86_CALLINL_BIG", "40")
        .output()
        .expect("spawn big opt-in check");
    assert!(
        out.status.success(),
        "big opt-in check failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn config_fields(c: &Config) -> Vec<(String, String)> {
    let s = format!("{c:?}");
    let body = s
        .strip_prefix("Config { ")
        .and_then(|s| s.strip_suffix(" }"))
        .expect("Config's Debug form");
    let (mut out, mut depth, mut cur) = (Vec::new(), 0i32, String::new());
    for ch in body.chars() {
        match ch {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    out.push(cur);
    out.iter()
        .filter_map(|f| f.trim().split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Pin `vmmate_x86::testkit::i386_engine_config()` to `vmmate_xtajit::i386_config()` when the
/// environment is unset: fails if any field drifts between the engine's real i386 default Config
/// and the builder `vmmate-x86`'s Linux-runnable `tests/callinl_i386.rs` uses.
#[test]
fn i386_engine_config_builder_matches_engine() {
    if let Some((k, _)) = std::env::vars().find(|(k, _)| {
        (k.starts_with("VMMATE_X86_") && k != "VMMATE_X86_LEVERS_FORCE")
            || matches!(k.as_str(), "VMMATE_SPIN_PARK" | "VMMATE_BOUNDARY_STATS")
    }) {
        eprintln!("x86/spin/boundary switch {k} is set in the environment: skipping drift pin");
        return;
    }
    let engine = vmmate_xtajit::i386_config();
    let builder = vmmate_x86::testkit::i386_engine_config();
    let ef = config_fields(&engine);
    let bf = config_fields(&builder);
    let diffs: Vec<String> = ef
        .iter()
        .zip(bf.iter())
        .filter(|(a, b)| a != b)
        .map(|((ek, ev), (bk, bv))| format!("  {ek}: engine={ev} vs builder({bk})={bv}"))
        .collect();
    assert_eq!(
        format!("{engine:?}"),
        format!("{builder:?}"),
        "vmmate_x86::testkit::i386_engine_config() drifted from vmmate_xtajit::i386_config():\n{}",
        diffs.join("\n")
    );
}
