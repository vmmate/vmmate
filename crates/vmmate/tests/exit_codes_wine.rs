//! Full Windows exit codes under real Wine: a program's 32-bit exit code reaches
//! `run` and `launch` results, not the 8 bits of its Unix wait status (1627 was 91, 3010 was 194,
//! 0xC0000005 was 5). Live: needs the engine, a base and llvm-mingw, so it runs only with
//! `VMMATE_LIVE=1` (optional `VMMATE_LIVE_BASE`, default `win64-ref1`) and skips otherwise.
//! One environment (an APFS clone, destroyed at the end).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use vmmate::mcp;
use vmmate::runtime::Runtime;

fn call(rt: &Runtime, tool: &str, a: Value) -> vmmate::error::Result<Value> {
    mcp::dispatch(rt, tool, &a).map(|o| o.json)
}

const PROBE: &str = r#"
#include <stdlib.h>
#include <string.h>
#include <windows.h>
int main(int argc, char **argv)
{
    if (argc < 2) return 0;
    if (!strcmp(argv[1], "av")) { *(volatile int *)(INT_PTR)8 = 1; return 0; }
    ExitProcess((UINT)strtoul(argv[1], NULL, 0));
}
"#;

/// The probe built for `triple` into `out`, or None without the toolchain.
#[allow(
    clippy::disallowed_methods,
    reason = "the host's cross compiler, not a guest program"
)]
fn build(cc_dir: &Path, triple: &str, out: &Path) -> Option<PathBuf> {
    let cc = cc_dir.join(format!("{triple}-gcc"));
    if !cc.is_file() {
        return None;
    }
    let src = out.join("exitcodes.c");
    std::fs::write(&src, PROBE).unwrap();
    let exe = out.join(format!("exitcodes-{triple}.exe"));
    let ok = Command::new(&cc)
        .args(["-O1", "-o"])
        .arg(&exe)
        .arg(&src)
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(exe)
}

#[test]
fn run_and_launch_report_the_full_windows_exit_code() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var("VMMATE_LIVE").as_deref() != Ok("1") {
        eprintln!("exit_codes_wine: skipped (set VMMATE_LIVE=1)");
        return;
    }
    let base = std::env::var("VMMATE_LIVE_BASE").unwrap_or_else(|_| "win64-ref1".into());
    let home = vmmate::default_home();
    if !home.join("bases").join(&base).is_dir() {
        eprintln!("exit_codes_wine: skipped (no base {base})");
        return;
    }
    let tmp = std::env::temp_dir().join(format!("exit-codes-wine-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let cc_dir = home.join("toolchains/llvm-mingw-20261006/bin");
    let probes: Vec<(&str, PathBuf)> = ["aarch64-w64-mingw32", "x86_64-w64-mingw32"]
        .into_iter()
        .filter_map(|t| build(&cc_dir, t, &tmp).map(|e| (t, e)))
        .collect();
    if probes.is_empty() {
        eprintln!(
            "exit_codes_wine: skipped (no llvm-mingw in {})",
            cc_dir.display()
        );
        return;
    }
    vmmate::envhost::enable(PathBuf::from(env!("CARGO_BIN_EXE_vmmate")));
    let engine = vmmate::engine_from_env(&home);
    let rt = Runtime::open(home.clone(), engine, vmmate::find_helpers()).expect("runtime");
    let e = call(&rt, "env_create", json!({"base": base})).unwrap();
    let id = e["env"].as_str().unwrap().to_string();
    let mut failures = Vec::new();
    for (triple, exe) in &probes {
        let dest = format!("C:\\exitcodes\\{triple}.exe");
        call(
            &rt,
            "install",
            json!({"env": id, "path": exe, "dest": dest}),
        )
        .expect("install");
        // (argument, expected code): ERROR_INSTALL_FAILURE's neighbour 1627 ERROR_FUNCTION_FAILED,
        // ERROR_SUCCESS_REBOOT_REQUIRED, ERROR_SUCCESS_RESTART_REQUIRED, a low byte of 0, a real
        // access violation (unhandled: the process ends with STATUS_ACCESS_VIOLATION), and 0
        for (arg, want) in [
            ("1627", 1627i64),
            ("3010", 3010),
            ("1641", 1641),
            ("0x100", 0x100),
            ("av", 0xC000_0005),
            ("0", 0),
        ] {
            let r = call(
                &rt,
                "run",
                json!({"env": id, "exe": dest, "args": [arg], "timeout_ms": 120000, "display": "headless"}),
            );
            match r {
                Ok(r) if r["exit_code"] == want && r["exit_code_source"] == "nt" => {
                    eprintln!(
                        "{triple} {arg}: exit {} ({})",
                        r["exit_code"], r["exit_code_source"]
                    );
                }
                Ok(r) => failures.push(format!(
                    "{triple} run {arg}: want {want}, got {} ({}), signal {}",
                    r["exit_code"], r["exit_code_source"], r["exit_signal"]
                )),
                Err(e) => failures.push(format!("{triple} run {arg}: {e}")),
            }
        }
        // a launch whose program ends inside the ready window: app_exited_early with the code
        let r = call(
            &rt,
            "launch",
            json!({"env": id, "exe": dest, "args": ["1627"], "ready_ms": 20000, "display": "headless"}),
        );
        match r {
            Err(vmmate::error::Error::AppExitedEarly {
                code: Some(1627), ..
            }) => {
                eprintln!("{triple} launch 1627: app_exited_early 1627");
            }
            other => failures.push(format!("{triple} launch 1627: {other:?}")),
        }
        let _ = call(&rt, "stop", json!({"env": id}));
    }
    // the log is the controller's (review exitcode1 F1), not in the environment's prefix; with
    // the engine's lane patch (VMMATE_LIVE_EXPECT_PID=1) its lines carry the Unix pid
    let log = home.join("run/exits").join(format!("{id}.log"));
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    eprintln!("exit log {}: {} lines", log.display(), text.lines().count());
    if !text.lines().any(|l| l.starts_with("exit ")) {
        failures.push(format!("no exit lines in {}", log.display()));
    }
    let prefix = e["dir"].as_str().map(PathBuf::from);
    if prefix.is_some_and(|p| p.join(".vmmate-exits.log").exists()) {
        failures.push("a log in the prefix".into());
    }
    if std::env::var("VMMATE_LIVE_EXPECT_PID").as_deref() == Ok("1")
        && !text
            .lines()
            .any(|l| l.split(' ').nth(3).is_some_and(|f| f.starts_with('p')))
    {
        failures.push(format!("no pid field in {}: {text:?}", log.display()));
    }
    let destroyed = call(&rt, "env_destroy", json!({"env": id}));
    let _ = std::fs::remove_dir_all(&tmp);
    destroyed.expect("destroy");
    if log.exists() {
        failures.push("the log outlived the environment".into());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
